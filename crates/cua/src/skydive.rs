//! The helper gets downscaled video. Only this controller can authorize input.
mod control;
mod daemon;
mod libexec;
mod overlay;
mod seat;
mod gesture;
mod private;
use control::Control;
use overlay::{Overlay, OverlayMode};
use anyhow::{ensure, Context, Result};
use gesture::{Executor, Gesture};
use image::{Rgba, RgbaImage};
use kmscua_proto::{Client, Rect};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(clap::Args, Debug)]
#[command(
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true,
    group(clap::ArgGroup::new("source").required(true).args(["display", "synthetic", "private"]))
)]
pub(crate) struct Options {
    #[command(subcommand)]
    cmd: Option<daemon::Subcmd>,
    /// Share the primary output by connector name. Requires a DMA-BUF grant.
    #[arg(long)]
    display: Option<String>,
    /// Accept follow-ups, :pause, :resume [instruction] and :stop on stdin.
    #[arg(long)]
    interactive: bool,
    /// Permit real input on the selected desktop. Physical input also requires seat monitoring.
    #[arg(long, requires_all = ["connect", "interactive"], conflicts_with = "synthetic")]
    execute: bool,
    /// Optional attempt cap for the whole session (default: unlimited).
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=5000))]
    max_actions: Option<u16>,
    /// GNOME Shell controls or visible annotations. Ink is captured in outgoing video.
    #[arg(long, conflicts_with_all = ["private", "synthetic"])]
    overlay: Option<OverlayMode>,
    /// Route STUN, UDP media, and signaling directly over a Cage L3 TUN interface.
    #[arg(long, value_name = "IFACE", env = "KMSCUA_SKYDIVE_TUN")]
    netns_tun: Option<String>,
    /// Generate a moving shape without opening the desktop or daemon.
    #[arg(long)]
    synthetic: bool,
    /// Contact Skydive using the Codex ChatGPT sign-in. Shares video and consumes usage.
    #[arg(long)]
    connect: bool,
    /// Declare macOS in the hosted computer protocol.
    #[arg(long, requires = "connect")]
    macos_compat: bool,
    /// Tell Skydive this display uses GNOME on Linux, including the Super shortcut.
    #[arg(long, requires = "connect", conflicts_with_all = ["private", "synthetic"])]
    gnome: bool,
    /// Show the last label as a native notification after capture ends.
    #[arg(long)]
    notify: bool,
    /// Maximum video frame rate.
    #[arg(long, default_value_t = 12, value_parser = clap::value_parser!(u8).range(1..=30))]
    fps: u8,
    /// Connected seconds (0 = unlimited, 1..=300 = fixed limit). Defaults to 30 or 300 with --interactive.
    #[arg(long, value_parser = clap::value_parser!(u16).range(0..=300))]
    seconds: Option<u16>,
    /// Text instruction. No microphone.
    #[arg(required = true)]
    prompt: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct SessionConfig {
    pub display: Option<String>,
    pub private_dir: Option<PathBuf>,
    pub synthetic: bool,
    pub interactive: bool,
    pub execute: bool,
    pub max_actions: Option<u16>,
    pub overlay: Option<OverlayMode>,
    pub netns_tun: Option<String>,
    pub connect: bool,
    pub macos_compat: bool,
    pub gnome: bool,
    pub notify: bool,
    pub fps: u8,
    pub seconds: u16,
}

pub(super) trait SessionObserver: Send + Sync {
    fn on_control(&self, ctl: Control);
    fn on_activity(&self);
    fn on_action_dispatched(&self);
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

// Frame timestamps are relative to daemon startup. Anchor their deltas
// to the local request that preceded the first capture. This deliberately
// overestimates the age of a frame by the initial setup latency.
#[cfg(any(feature = "live-stream", test))]
struct CaptureClock {
    opened: Instant,
    first_us: Option<u64>,
}

#[cfg(any(feature = "live-stream", test))]
impl CaptureClock {
    fn captured(&mut self, us: u64) -> Result<Instant> {
        let first = *self.first_us.get_or_insert(us);
        let elapsed = us.checked_sub(first).context("capture clock reset")?;
        let at = self
            .opened
            .checked_add(Duration::from_micros(elapsed))
            .context("invalid capture timestamp")?;
        ensure!(
            at <= Instant::now(),
            "capture timestamp ahead of local clock"
        );
        Ok(at)
    }
}

#[cfg(feature = "live-stream")]
struct Feed {
    clock: CaptureClock,
    stream: kmscua_stream::Stream,
    discard_pending: bool,
}

#[cfg(feature = "live-stream")]
struct Display {
    session: String,
    revision: u64,
    region: kmscua_proto::Rect,
    feed: Option<Feed>,
}

#[cfg(feature = "live-stream")]
impl Display {
    fn next(&mut self, client: &Client, fps: u8, size: (u32, u32)) -> Result<(RgbaImage, Instant)> {
        ensure!(
            seat::active()? == self.session,
            "active session changed"
        );
        let feed = match &mut self.feed {
            Some(feed) => feed,
            None => self.feed.insert(Feed {
                clock: CaptureClock { opened: Instant::now(), first_us: None },
                stream: kmscua_stream::Stream::open(client.socket_path(), fps)?,
                discard_pending: false,
            }),
        };
        if std::mem::take(&mut feed.discard_pending) {
            feed.stream.next_frame()?;
        }
        let (header, rgba) = feed.stream.next_frame()?;
        let earliest = feed.clock.captured(header.captured_us)?;
        ensure!(
            header.layout_rev == self.revision
                && header.region == self.region
                && rgba.dimensions() == (self.region.width, self.region.height),
            "selected display must match the unchanged primary scanout"
        );
        let scaled =
            image::imageops::resize(&rgba, size.0, size.1, image::imageops::FilterType::Nearest);
        ensure!(
            seat::active()? == self.session,
            "active session changed"
        );
        Ok((scaled, earliest))
    }
}

// Fit the negotiated H.264 Baseline level, including macroblock padding.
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

enum InputPermit {
    Disarmed,
    AwaitingFrame,
    Fresh(Instant),
}

enum Source {
    Synthetic(Panel),
    Private(private::Desktop),
    #[cfg(feature = "live-stream")]
    Physical(Display),
}

impl Source {
    fn region(&self) -> Rect {
        match self {
            Self::Synthetic(_) => Rect {
                x: 0,
                y: 0,
                width: 640,
                height: 360,
            },
            Self::Private(d) => d.region,
            #[cfg(feature = "live-stream")]
            Self::Physical(d) => d.region,
        }
    }

    fn next(
        &mut self,
        _client: &Client,
        cfg: &SessionConfig,
        size: (u32, u32),
    ) -> Result<(RgbaImage, Instant)> {
        let now = Instant::now();
        match self {
            Self::Synthetic(p) => Ok((p.next(), now)),
            Self::Private(d) => Ok((d.next(size, cfg.execute)?, now)),
            #[cfg(feature = "live-stream")]
            Self::Physical(d) => d.next(_client, cfg.fps, size),
        }
    }

    fn clear(&mut self, executor: &mut Option<Executor<'_>>, _paused: bool) {
        if let Some(e) = executor {
            e.clear()
        }
        match self {
            Self::Private(d) => d.clear(),
            #[cfg(feature = "live-stream")]
            Self::Physical(d) => {
                if _paused {
                    d.feed = None;
                } else if let Some(feed) = &mut d.feed {
                    feed.discard_pending = true;
                }
            }
            Self::Synthetic(_) => {}
        }
    }
}

// Reserve the control strip even when the user opted into visible ink.
fn avoids_bar(gesture: &Gesture, region: Rect) -> bool {
    let below = |y: i32| {
        i64::from(y) - i64::from(region.y) >= i64::from((region.height * 12).div_ceil(100))
    };
    match gesture {
        Gesture::Move { y, .. } => below(*y),
        Gesture::Click { at, .. } | Gesture::Scroll { at, .. } => at.is_none_or(|p| below(p.1)),
        Gesture::Drag { from, to, .. } => from.is_none_or(|p| below(p.1)) && below(to.1),
        _ => true,
    }
}

fn mask_bar(image: &mut RgbaImage) {
    let rows = (image.height() * 12).div_ceil(100);
    let end = (rows * image.width() * 4) as usize;
    for p in image.as_mut()[..end].chunks_exact_mut(4) {
        p.copy_from_slice(&[0, 0, 0, 255]);
    }
}

struct Transport(Arc<Mutex<Child>>);
impl Drop for Transport {
    fn drop(&mut self) {
        let mut child = self.0.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub(crate) fn run(client: &Client, private_dir: Option<&Path>, opts: &Options) -> Result<()> {
    if let Some(cmd) = &opts.cmd {
        return daemon::run_subcmd(client, private_dir, cmd);
    }
    let prompt = opts
        .prompt
        .as_deref()
        .context("supply a prompt or a skydive subcommand")?;
    let cfg = SessionConfig {
        display: opts.display.clone(),
        private_dir: private_dir.map(Path::to_path_buf),
        synthetic: opts.synthetic,
        interactive: opts.interactive,
        execute: opts.execute,
        max_actions: opts.max_actions,
        overlay: opts.overlay,
        netns_tun: opts.netns_tun.clone(),
        connect: opts.connect,
        macos_compat: opts.macos_compat,
        gnome: opts.gnome,
        notify: opts.notify,
        fps: opts.fps,
        seconds: opts
            .seconds
            .unwrap_or(if opts.interactive { 300 } else { 30 }),
    };
    run_session(client, &cfg, prompt, cfg.interactive, None)
}

pub(super) fn run_session(
    client: &Client,
    cfg: &SessionConfig,
    prompt: &str,
    read_stdin: bool,
    observer: Option<Arc<dyn SessionObserver>>,
) -> Result<()> {
    ensure!(
        !prompt.trim().is_empty() && prompt.len() <= 16384,
        "expected 1–16384 bytes of text"
    );
    if cfg.synthetic {
        return serve(
            client,
            cfg,
            prompt,
            read_stdin,
            observer,
            Source::Synthetic(Panel(0)),
            None,
        );
    }
    if let Some(dir) = &cfg.private_dir {
        return serve(
            client,
            cfg,
            prompt,
            read_stdin,
            observer,
            Source::Private(private::Desktop::open(dir)?),
            None,
        );
    }
    #[cfg(feature = "live-stream")]
    {
        let name = cfg.display.as_deref().context("select a display")?;
        let (session, revision, region) = seat::select_display(client, name, cfg.execute)?;
        let executor = cfg
            .execute
            .then(|| Executor::new(client, &session, revision, cfg.gnome, region))
            .transpose()?;
        let display = Display {
            session,
            revision,
            region,
            feed: None,
        };
        serve(
            client,
            cfg,
            prompt,
            read_stdin,
            observer,
            Source::Physical(display),
            executor,
        )
    }
    #[cfg(not(feature = "live-stream"))]
    anyhow::bail!("physical desktop video requires the cua/live-stream feature")
}

fn message(reader: &mut impl Read, max: usize) -> Result<Vec<u8>> {
    let mut len = [0; 4];
    reader.read_exact(&mut len)?;
    let size = u32::from_le_bytes(len) as usize;
    ensure!(
        (1..=max).contains(&size),
        "invalid transport message length"
    );
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn serve(
    client: &Client,
    cfg: &SessionConfig,
    prompt: &str,
    read_stdin: bool,
    observer: Option<Arc<dyn SessionObserver>>,
    mut source: Source,
    mut executor: Option<Executor<'_>>,
) -> Result<()> {
    let region = source.region();
    let size = video_size(region.width, region.height)?;
    let path = libexec::resolve_helper("cua-skydive")?;
    let mut command = Command::new(&path);
    command
        .env_clear()
        .args([
            "--width",
            &size.0.to_string(),
            "--height",
            &size.1.to_string(),
            "--fps",
            &cfg.fps.to_string(),
            "--seconds",
            &cfg.seconds.to_string(),
            "--managed",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if cfg.gnome {
        command.arg("--gnome");
    }
    if cfg.notify {
        command.arg("--return-label");
    }
    if cfg.interactive {
        command.arg("--interactive");
    }
    if cfg.private_dir.is_some() {
        command.arg("--private-desktop");
    }
    if cfg.overlay == Some(OverlayMode::Ink) {
        eprintln!("Ink and controls will be visible in the shared video.");
        command.arg("--ink");
    }
    if let Some(iface) = &cfg.netns_tun {
        command.arg("--netns-tun").arg(iface);
    }
    if cfg.macos_compat {
        command.arg("--macos-compat");
    }
    if cfg.connect {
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
    let mut child = command
        .spawn()
        .with_context(|| format!("start {} (install beside cua)", path.display()))?;
    let mut input = child.stdin.take().context("missing transport pipe")?;
    let mut output = child.stdout.take().context("missing credit pipe")?;
    let transport = Transport(Arc::new(Mutex::new(child)));
    let ctl = Control::new(
        Arc::downgrade(&transport.0),
        executor.as_ref().map(|_| client.clone()),
        cfg.execute,
    )?;
    let mut overlay = cfg
        .overlay
        .map(|mode| {
            Overlay::start(
                mode,
                cfg.display
                    .as_deref()
                    .context("overlay requires a physical display")?,
                size,
                ctl.clone(),
            )
        })
        .transpose()?;
    if let Some(obs) = &observer {
        obs.on_control(ctl.clone());
    }
    if read_stdin {
        ctl.interactive();
    }
    let mut exchange = || -> Result<Option<String>> {
        input.write_all(&(prompt.len() as u32).to_le_bytes())?;
        input.write_all(prompt.as_bytes())?;
        let mut credit = [0];
        let mut remaining = cfg.max_actions;
        let has_budget = |rem: Option<u16>| rem.is_none_or(|n| n > 0);
        let mut generation = 0;
        let mut permit = InputPermit::Disarmed;
        let mut last_text = None;
        while output.read(&mut credit)? != 0 {
            let (epoch, paused) = ctl.snapshot();
            if generation != epoch {
                generation = epoch;
                last_text = None;
                permit = if epoch == 1 { InputPermit::AwaitingFrame } else { InputPermit::Disarmed };
                source.clear(&mut executor, paused);
                if let Some(ui) = &mut overlay {
                    ui.status(paused, cfg.execute && !matches!(permit, InputPermit::Disarmed) && has_budget(remaining))?;
                }
            }
            match credit[0] {
                b'L' if cfg.notify => {
                    return Ok(Some(String::from_utf8(message(&mut output, 4096)?)?))
                }
                b'F' => {
                    if paused {
                        input.write_all(b"P")?;
                        continue;
                    }
                    if has_budget(remaining) {
                        if let Some(e) = &mut executor {
                            e.observe();
                        }
                    }
                    let (mut image, captured) = source.next(client, cfg, size)?;
                    ensure!(image.dimensions() == size, "video dimensions changed");
                    if cfg.overlay == Some(OverlayMode::Controls) {
                        mask_bar(&mut image);
                    }
                    let Some(text) = ctl.take_prompt(epoch) else {
                        input.write_all(b"P")?;
                        continue;
                    };
                    if text.is_some() {
                        permit = InputPermit::AwaitingFrame;
                        if let Some(ui) = &mut overlay {
                            ui.status(false, cfg.execute && has_budget(remaining))?;
                        }
                        if ctl.cancelled(epoch) {
                            input.write_all(b"P")?;
                            continue;
                        }
                    }
                    input.write_all(if text.is_some() { b"T" } else { b"V" })?;
                    input.write_all(&epoch.to_le_bytes())?;
                    if let Some(text) = text {
                        input.write_all(&(text.len() as u32).to_le_bytes())?;
                        input.write_all(text.as_bytes())?;
                    }
                    input.write_all(image.as_raw())?;
                    if !matches!(permit, InputPermit::Disarmed) {
                        permit = InputPermit::Fresh(captured);
                    }
                }
                b'A' | b'D' => {
                    let mut serial = [0; 8];
                    output.read_exact(&mut serial)?;
                    let value: serde_json::Value =
                        serde_json::from_slice(&message(&mut output, 65536)?)?;
                    if let Some(obs) = &observer {
                        obs.on_activity();
                    }
                    let current = u64::from_le_bytes(serial) == epoch && !ctl.cancelled(epoch);
                    let ok = if !current {
                        false
                    } else if credit[0] == b'D' {
                        overlay::present(
                            overlay.as_mut(),
                            value,
                            &mut last_text,
                            &mut std::io::stderr(),
                        )?
                    } else if cfg.execute && !matches!(permit, InputPermit::Disarmed) && has_budget(remaining) {
                        let gesture = Gesture::parse(&value, size, region);
                        let token = std::mem::replace(&mut permit, InputPermit::AwaitingFrame);
                        let fresh = match (token, &mut source, &gesture) {
                            (InputPermit::Fresh(t), _, _) => t.elapsed() < Duration::from_secs(1),
                            (InputPermit::AwaitingFrame, Source::Private(d), Ok(g)) => d.refresh_click(g, size)?,
                            _ => false,
                        };
                        if !fresh {
                            eprintln!("Gesture refused. Waiting for a fresh frame.");
                            input.write_all(&[0])?;
                            continue;
                        }
                        if let Some(rem) = &mut remaining {
                            *rem -= 1;
                        }
                        let result = gesture.and_then(|gesture| {
                            ensure!(
                                cfg.overlay.is_none() || avoids_bar(&gesture, region),
                                "reserved overlay area"
                            );
                            ensure!(!ctl.cancelled(epoch), "cancelled");
                            if let Source::Private(d) = &mut source {
                                d.execute(&gesture)
                            } else {
                                gesture.execute(
                                    executor.as_mut().context("no physical executor")?,
                                    &|| ctl.cancelled(epoch),
                                )
                            }
                        });
                        #[cfg(feature = "live-stream")]
                        if let Source::Physical(d) = &mut source {
                            if let Some(feed) = &mut d.feed {
                                feed.discard_pending = true;
                            }
                        }
                        if result.is_err() {
                            source.clear(&mut executor, paused);
                        } else if let Some(obs) = &observer {
                            obs.on_action_dispatched();
                        }
                        match remaining {
                            Some(left) => eprintln!(
                                "Gesture {}. {left} attempts left.",
                                if result.is_ok() {
                                    "dispatched"
                                } else {
                                    "refused"
                                }
                            ),
                            None => eprintln!(
                                "Gesture {}.",
                                if result.is_ok() {
                                    "dispatched"
                                } else {
                                    "refused"
                                }
                            ),
                        }
                        if remaining == Some(0) {
                            if let Some(ui) = &mut overlay {
                                ui.status(false, false)?;
                            }
                        }
                        result.is_ok()
                    } else {
                        false
                    };
                    input.write_all(&[u8::from(ok)])?;
                }
                _ => anyhow::bail!("unknown transport request"),
            }
        }
        Ok(None)
    };
    let label = exchange();
    drop(input);
    if ctl.stopped() {
        return Ok(());
    }
    let label = label?;
    let status = transport.0.lock().unwrap().wait()?;
    ensure!(status.success() || ctl.stopped(), "Skydive session failed");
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
    fn requires_one_source_and_explicit_input_authority() {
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
        assert!(parse(&["--synthetic", "--execute", "--connect", "--interactive"]).is_err());
        assert!(parse(&["--private", "demo", "--display", "DP-1"]).is_err());
        assert!(parse(&["--private", "demo", "--overlay", "ink"]).is_err());
        assert!(parse(&[
            "--private",
            "demo",
            "--execute",
            "--connect",
            "--interactive"
        ])
        .is_ok());
        assert!(parse(&["--display", "DP-1", "--execute", "--connect"]).is_err());
        assert!(parse(&["--display", "DP-1", "--execute", "--interactive"]).is_err());
        assert!(parse(&["--display", "DP-1", "--fps", "31"]).is_err());
        let crate::Cmd::Skydive(opts) = parse(&["--synthetic"]).unwrap().cmd else {
            unreachable!();
        };
        assert!(!opts.connect && !opts.macos_compat && opts.netns_tun.is_none());
        assert!(opts.max_actions.is_none());
        assert!(parse(&["--synthetic", "--macos-compat"]).is_err());
        let crate::Cmd::Skydive(opts) =
            parse(&["--synthetic", "--netns-tun", "tun0", "--macos-compat", "--connect"])
                .unwrap()
                .cmd
        else {
            unreachable!();
        };
        assert_eq!(opts.netns_tun.as_deref(), Some("tun0"));
    }

    #[test]
    fn parses_all_daemon_subcommands_without_conflicting_with_oneshot() {
        use clap::Parser;
        let parse_raw = |argv: &[&str]| crate::Args::try_parse_from(argv.iter().copied());

        // serve requires one source
        assert!(parse_raw(&["cua", "skydive", "serve"]).is_err());
        assert!(parse_raw(&["cua", "skydive", "serve", "--synthetic", "--idle-ttl", "90"]).is_ok());
        assert!(parse_raw(&[
            "cua",
            "skydive",
            "serve",
            "--private",
            "/tmp/priv",
            "--socket",
            "/tmp/sky.sock",
            "--connect",
            "--execute",
        ])
        .is_ok());
        assert!(parse_raw(&[
            "cua",
            "skydive",
            "serve",
            "--display",
            "DP-1",
            "--netns-tun",
            "tun0",
            "--connect",
            "--execute",
            "--macos-compat",
            "--gnome",
            "--overlay",
            "controls",
            "--fps",
            "15",
            "--notify",
        ])
        .is_ok());

        // control client subcommands
        assert!(parse_raw(&["cua", "skydive", "send", "--socket", "/tmp/s.sock", "hello"]).is_ok());
        assert!(parse_raw(&["cua", "skydive", "pause", "--socket", "/tmp/s.sock"]).is_ok());
        assert!(parse_raw(&["cua", "skydive", "resume"]).is_ok());
        assert!(parse_raw(&["cua", "skydive", "resume", "--socket", "/tmp/s.sock", "next"]).is_ok());
        assert!(parse_raw(&["cua", "skydive", "stop"]).is_ok());
        assert!(parse_raw(&["cua", "skydive", "status", "--json"]).is_ok());
        assert!(parse_raw(&["cua", "skydive", "shutdown", "--socket", "/tmp/s.sock"]).is_ok());
    }

    #[test]
    fn capture_clock_uses_deltas_from_a_running_daemon() -> Result<()> {
        let opened = Instant::now() - Duration::from_secs(1);
        let mut clock = CaptureClock {
            opened,
            first_us: None,
        };
        let uptime = 7 * 86_400_000_000;
        assert_eq!(clock.captured(uptime)?, opened);
        assert_eq!(
            clock.captured(uptime + 80_000)?,
            opened + Duration::from_millis(80)
        );
        assert!(clock.captured(0).is_err());
        assert!(clock.captured(u64::MAX).is_err());
        Ok(())
    }

    #[test]
    fn masks_bar_and_reserves_its_input_area() {
        let mut img = RgbaImage::from_pixel(320, 360, Rgba([255; 4]));
        mask_bar(&mut img);
        assert_eq!(img.get_pixel(319, 43).0, [0, 0, 0, 255]);
        assert_eq!(img.get_pixel(319, 44).0, [255; 4]);
        let region = Rect {
            x: 10,
            y: -120,
            width: 320,
            height: 360,
        };
        assert!(!avoids_bar(&Gesture::Move { x: 15, y: -77 }, region));
        assert!(avoids_bar(&Gesture::Move { x: 15, y: -76 }, region));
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
