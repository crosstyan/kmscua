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
    #[arg(long, default_value = kmscua::DEFAULT_SOCKET, help = "Unix socket to listen on")]
    socket: PathBuf,
    #[arg(
        long,
        default_value = "kmscua",
        help = "Group that may connect (socket is chgrp'd to it, mode 0660)"
    )]
    group: String,
    #[arg(long, help = "Do not chgrp the socket (keep it root-only, for testing with sudo)")]
    no_group: bool,
    #[arg(
        long,
        env = "KMSCUA_OWNER",
        help = "Also chown the socket to this user, so they can connect before their next login picks up the group (env KMSCUA_OWNER)"
    )]
    owner: Option<String>,
    #[arg(
        long,
        env = "KMSCUA_STREAM_USER",
        help = "Allow this trusted local user to receive raw primary scanout DMA-BUFs. Disabled by default. The user must also have access to the socket"
    )]
    stream_user: Option<String>,
    #[arg(
        long,
        env = "KMSCUA_STREAM_ONLY_USER",
        help = "Allow this local user to read status/displays/cursor and receive raw primary scanout DMA-BUFs while rejecting all input and layout operations when distinct from the control user"
    )]
    stream_only_user: Option<String>,
    #[arg(long, help = "DRM device (default: auto-detect the card with an active CRTC)")]
    device: Option<String>,
    #[arg(
        long,
        default_value_t = 0,
        help = "Capture only this CRTC (default: every active one, arranged by the layout `cua layout` pushes; until then only the first is captured)"
    )]
    crtc: u32,
    #[arg(long, help = "libdrmtap privilege helper, for running without CAP_SYS_ADMIN")]
    helper: Option<String>,
    #[arg(
        long,
        env = "KMSCUA_SEAT",
        help = "Name the uinput devices `kmscua@<seat> …` so a udev rule can give them to a compositor on another seat (the virtual desktop). Default: the plain names, which land on seat0 like a physical keyboard"
    )]
    seat: Option<String>,
    #[arg(
        long,
        default_value = "/var/lib/kmscua/layout.json",
        env = "KMSCUA_LAYOUT_FILE",
        help = "Where the last pushed monitor layout is kept, so it survives a daemon restart. It is re-checked against the connected displays"
    )]
    layout_file: PathBuf,
    #[arg(long, help = "Probe capture and input, print status JSON, exit")]
    check: bool,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();
    log::info!("cuad {}", env!("KMSCUA_BUILD"));

    let mut capture =
        capture::Capturer::open(args.device.clone(), args.crtc, args.helper.clone(), args.seat.as_deref())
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
    let peer_policy = server::PeerPolicy {
        control_uid: args.owner.as_deref().map(server::lookup_uid).transpose()?,
        stream_uid: args.stream_user.as_deref().map(server::lookup_uid).transpose()?,
        stream_only_uid: args.stream_only_user.as_deref().map(server::lookup_uid).transpose()?,
    };
    peer_policy.validate()?;
    let mut daemon =
        server::Daemon::new(capture, input, args.layout_file.clone(), peer_policy, args.seat.as_deref());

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
