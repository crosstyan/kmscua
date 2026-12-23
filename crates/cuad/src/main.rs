//! cuad: the privileged half of kmscua.
//!
//! Runs as root (or with CAP_SYS_ADMIN for the DRM side and rw /dev/uinput).
//! Owns one libdrmtap context per active CRTC and three uinput devices for its
//! whole lifetime, and answers requests on a unix socket. It never talks to
//! a compositor: the one thing only the compositor knows, how the monitors
//! are arranged, the client reads there and pushes here (`cua layout`).

mod capture;
mod input;
mod keymap;
mod server;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "cuad", version = env!("KMSCUA_BUILD"), about)]
struct Args {
    /// Unix socket to listen on.
    #[arg(long, default_value = kmscua_proto::DEFAULT_SOCKET)]
    socket: PathBuf,
    /// Group that may connect (socket is chgrp'd to it, mode 0660).
    #[arg(long, default_value = "kmscua")]
    group: String,
    /// Do not chgrp the socket (keep it root-only, for testing with sudo).
    #[arg(long)]
    no_group: bool,
    /// Also chown the socket to this user, so they can connect before their
    /// next login picks up the group (env KMSCUA_OWNER).
    #[arg(long, env = "KMSCUA_OWNER")]
    owner: Option<String>,
    /// Allow this trusted local user to receive raw primary scanout DMA-BUFs.
    /// Disabled by default. The user must also have access to the socket.
    #[arg(long, env = "KMSCUA_STREAM_USER")]
    stream_user: Option<String>,
    /// DRM device (default: auto-detect the card with an active CRTC).
    #[arg(long)]
    device: Option<String>,
    /// Capture only this CRTC (default: every active one, arranged by the
    /// layout `cua layout` pushes; until then only the first is captured).
    #[arg(long, default_value_t = 0)]
    crtc: u32,
    /// libdrmtap privilege helper, for running without CAP_SYS_ADMIN.
    #[arg(long)]
    helper: Option<String>,
    /// Name the uinput devices `kmscua@<seat> …` so a udev rule can give them
    /// to a compositor on another seat (the virtual desktop). Default: the
    /// plain names, which land on seat0 like a physical keyboard.
    #[arg(long, env = "KMSCUA_SEAT")]
    seat: Option<String>,
    /// Where the last pushed monitor layout is kept, so it survives a
    /// daemon restart. It is re-checked against the connected displays.
    #[arg(long, default_value = "/var/lib/kmscua/layout.json", env = "KMSCUA_LAYOUT_FILE")]
    layout_file: PathBuf,
    /// Probe capture and input, print status JSON, exit.
    #[arg(long)]
    check: bool,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();
    log::info!("cuad {}", env!("KMSCUA_BUILD"));

    let mut capture = capture::Capturer::open(args.device.clone(), args.crtc, args.helper.clone())
        .context("open DRM capture")?;
    match server::load_layout(&args.layout_file) {
        Ok(Some(monitors)) => match capture.set_layout(monitors) {
            Ok(_) => log::info!("layout restored from {}", args.layout_file.display()),
            Err(e) => log::warn!(
                "saved layout {} does not fit the connected displays ({e:#}); single-display default until `cua layout` runs",
                args.layout_file.display()
            ),
        },
        Ok(None) => {}
        Err(e) => log::warn!("ignoring {}: {e:#}", args.layout_file.display()),
    }
    let desktop = capture.desktop_rect().context("determine desktop rect")?;
    log::info!(
        "desktop {}x{} at ({},{}), gpu driver {:?}, cursor {}",
        desktop.width,
        desktop.height,
        desktop.x,
        desktop.y,
        capture.gpu_driver(),
        if capture.cursor_supported() { "ok" } else { "unavailable" }
    );
    let input = input::Input::create(desktop, args.seat.as_deref()).context("create uinput devices")?;
    let stream_uid = args.stream_user.as_deref().map(server::lookup_uid).transpose()?;
    let mut daemon = server::Daemon::new(
        capture,
        input,
        args.layout_file.clone(),
        stream_uid,
        args.seat.as_deref(),
    );

    if args.check {
        let (info, bytes) = daemon.screenshot(Some(1280))?;
        let out = std::env::temp_dir().join("cuad-check.png");
        std::fs::write(&out, &bytes)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "screenshot": info,
                "written": out,
                "desktop": desktop,
            }))?
        );
        daemon.input.release_all();
        return Ok(());
    }

    let group = if args.no_group { None } else { Some(args.group.as_str()) };
    let result = daemon.serve(&args.socket, group, args.owner.as_deref());
    daemon.input.release_all();
    result
}
