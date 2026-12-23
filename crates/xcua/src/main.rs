use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use kmscua_mcp::{Backend, ServeOptions};
use kmscua_proto::{ImageFormat, Request, ScreenshotInfo};
use serde_json::json;
use xcua::xvfb::{self, Owner, State, Up};
use xcua::XBackend;

struct Out {
    text: String,
    json: serde_json::Value,
}

impl Out {
    fn ok(text: impl Into<String>, json: serde_json::Value) -> Self {
        Self { text: text.into(), json }
    }
}

#[derive(Parser)]
#[command(
    name = "xcua",
    version = env!("KMSCUA_BUILD"),
    about = "kmscua's computer-use tools over X11 (Xvfb), in one unprivileged process"
)]
struct Cli {
    /// Directory for the env file and PID
    /// [default: $XDG_STATE_HOME/xcua or ~/.local/state/xcua].
    #[arg(long, global = true, env = "XCUA_STATE_DIR")]
    state_dir: Option<PathBuf>,
    /// X display to use: ":N", or "env" for the shell's $DISPLAY. Without
    /// it xcua uses its own Xvfb (started if needed) and never $DISPLAY.
    /// Only `up` records it in the state dir; other commands use it for the
    /// one run.
    #[arg(long, global = true)]
    display: Option<String>,
    /// Screen size WxH if an Xvfb has to be started [default: 1920x1080].
    /// `up` refuses when xcua's display already runs at another size.
    #[arg(long, global = true)]
    size: Option<String>,
    /// Print the result as JSON (errors too, as {"ok": false, "error": …}).
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Make sure a display answers: start (or adopt) xcua's Xvfb, which
    /// stays until `xcua down`, or record --display as the one to use.
    /// Idempotent.
    Up {
        /// Stop xcua's running Xvfb (and its window manager) and start a
        /// new one, at --size. Apps on the old one close.
        #[arg(long)]
        restart: bool,
        /// Window manager: `auto` (the first installed of jwm, openbox,
        /// fluxbox, icewm, twm), `none` (stop it), or a command. Default:
        /// leave it as it is (none on a new display). Browsers want one.
        #[arg(long)]
        wm: Option<String>,
    },
    /// Stop the Xvfb xcua started and forget the display.
    Down,
    /// Display, Xvfb pid and owner, env file.
    Status,
    /// Serve the MCP tools on stdio. Starts an Xvfb when none answers; one
    /// started here stops when this process exits (run `xcua up` first to
    /// keep it).
    Mcp {
        /// Longest side of screenshots sent to the model.
        #[arg(long)]
        max_side: Option<u32>,
        /// Capture through MIT-SHM (memfd), falling back to GetImage.
        /// XCUA_SHM=1 turns it on, 0/false/no/off or empty leave it off.
        #[arg(long, env = "XCUA_SHM", value_parser = clap::builder::FalseyValueParser::new())]
        shm: bool,
    },
    Screenshot {
        #[arg(short, long, default_value = "screenshot.png")]
        output: PathBuf,
        /// Longest side of the image; coordinates scale with it.
        #[arg(long)]
        max_side: Option<u32>,
        #[arg(long)]
        jpeg: bool,
        #[arg(long)]
        no_cursor: bool,
        #[arg(long, env = "XCUA_SHM", value_parser = clap::builder::FalseyValueParser::new())]
        shm: bool,
    },
    /// Display, extensions, capture path, focus, window manager.
    Doctor,
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .target(env_logger::Target::Stderr)
        .init();
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            // Usage errors honour --json too; help and --version do not.
            let wants_json = std::env::args().any(|a| a == "--json");
            if wants_json && e.use_stderr() {
                println!("{}", json!({ "ok": false, "error": e.to_string().trim() }));
                std::process::exit(2);
            }
            e.exit();
        }
    };
    let json = cli.json;
    let code = match run(cli) {
        Ok(out) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&out.json).unwrap_or_default());
            } else if !out.text.is_empty() {
                println!("{}", out.text);
            }
            0
        }
        Err(e) => {
            if json {
                println!("{}", json!({ "ok": false, "error": format!("{e:#}") }));
            } else {
                eprintln!("xcua: error: {e:#}");
            }
            1
        }
    };
    std::process::exit(code);
}

fn run(cli: Cli) -> Result<Out> {
    let state = State::new(cli.state_dir.clone())?;
    let display = xvfb::explicit(cli.display.as_deref())?;
    let display = display.as_deref();
    let size_opt = cli.size.as_deref().map(xvfb::parse_size).transpose()?;
    let size = size_opt.unwrap_or(xvfb::DEFAULT_SIZE);
    match &cli.cmd {
        Cmd::Up { restart, wm } => {
            let opts = xvfb::UpOpts { size: size_opt, restart: *restart, wm: wm.clone() };
            let (up, notes) = xvfb::up_with(&state, display, Owner::Up, size, &opts)?;
            let (kind, pid) = match &up {
                Up::Attached { .. } => ("attached", None),
                Up::Reused { pid, .. } => ("reused", Some(*pid)),
                Up::Started { pid, .. } => ("started", Some(*pid)),
            };
            let screen = xvfb::display_size(up.display()).map(|(w, h)| format!("{w}x{h}"));
            let mut text = format!("{}{}", describe_up(&up), screen.as_deref().map(|s| format!(", {s}")).unwrap_or_default());
            for n in &notes {
                text.push_str(&format!("\n{n}"));
            }
            text.push_str(&format!("\nexport DISPLAY={}  (also in {})", up.display(), state.env_path().display()));
            Ok(Out::ok(
                text,
                json!({ "ok": true, "result": kind, "display": up.display(), "size": screen, "pid": pid, "env_file": state.env_path(), "notes": notes, "wm": state.wm().map(|(c, p, alive)| json!({ "cmd": c, "pid": p.pid, "alive": alive })) }),
            ))
        }
        Cmd::Down => {
            let msg = xvfb::down(&state)?;
            Ok(Out::ok(msg.clone(), json!({ "ok": true, "message": msg })))
        }
        Cmd::Status => {
            let text = xvfb::status(&state);
            Ok(Out::ok(
                text.trim_end(),
                json!({ "state_dir": state.dir, "display": state.display(), "pid": state.pid().map(|p| p.pid), "text": text }),
            ))
        }
        Cmd::Mcp { max_side, shm } => {
            mcp(&state, display, size, *shm, *max_side)?;
            Ok(Out::ok("", json!({ "ok": true })))
        }
        Cmd::Screenshot { output, max_side, jpeg, no_cursor, shm } => {
            let display = ensure(&state, display, size, size_opt.is_some())?;
            let backend = XBackend::open(&display, *shm)?;
            let jpg = matches!(output.extension().and_then(|e| e.to_str()), Some("jpg" | "jpeg"));
            let format = if *jpeg || jpg { ImageFormat::Jpeg } else { ImageFormat::Png };
            let reply = backend.call(&Request::Screenshot {
                format, max_side: *max_side, cursor: Some(!no_cursor), quality: None, region: None,
            })?;
            let info: ScreenshotInfo = reply.data()?;
            std::fs::write(output, &reply.payload)?;
            Ok(Out::ok(
                format!("{}: {}x{} of {}x{} on {display}", output.display(), info.width, info.height, info.source_width, info.source_height),
                json!({ "path": output, "display": display, "info": info }),
            ))
        }
        Cmd::Doctor => doctor(&state, display, size),
    }
}

fn describe_up(up: &Up) -> String {
    match up {
        Up::Attached { display } => format!("attached to {display}"),
        Up::Reused { display, pid } => format!("already up: {display} (Xvfb pid {pid})"),
        Up::Started { display, pid } => format!("started Xvfb on {display} (pid {pid}); it stays until `xcua down`"),
    }
}

/// The display for a one-shot command. `--display` is used as given and
/// the state dir is not touched; otherwise `up`, with a line on stderr when
/// an Xvfb had to be started (it stays, as after `xcua up`). A running
/// display is used whatever its size; an explicit `--size` that differs
/// gets a warning, since only `up --restart` changes it.
fn ensure(state: &State, display: Option<&str>, size: (u32, u32), size_explicit: bool) -> Result<String> {
    if let Some(d) = display {
        if !xvfb::answers(d) {
            bail!("no X server answers on {d}");
        }
        return Ok(d.to_string());
    }
    let up = xvfb::up(state, None, size, Owner::Up)?;
    if matches!(up, Up::Started { .. }) {
        eprintln!("{}", describe_up(&up));
    } else if size_explicit {
        if let Some((w, h)) = xvfb::display_size(up.display()).filter(|&s| s != size) {
            eprintln!(
                "xcua: {} runs at {w}x{h}, not {}x{}; using it as it is (`xcua up --size {}x{} --restart` changes it)",
                up.display(),
                size.0,
                size.1,
                size.0,
                size.1
            );
        }
    }
    Ok(up.display().to_string())
}

fn mcp(state: &State, display: Option<&str>, size: (u32, u32), shm: bool, max_side: Option<u32>) -> Result<()> {
    let me = std::process::id();
    // Before the runtime: the Xvfb must not inherit tokio's threads' state.
    // With --display the state dir is not touched and nothing is released.
    let d = match display {
        Some(d) => ensure(state, Some(d), size, false)?,
        None => {
            let up = xvfb::up(state, None, size, Owner::Mcp(me))?;
            log::info!("xcua mcp: {up:?}");
            up.display().to_string()
        }
    };
    let run = || -> Result<()> {
        let mut backend = XBackend::open(&d, shm)?;
        if display.is_none() {
            // Our Xvfb went away (another mcp stopped it, it crashed): find
            // or start one again, as a user of it.
            let st = state.clone();
            backend = backend.with_reup(Box::new(move || Ok(xvfb::up(&st, None, size, Owner::Mcp(me))?.display().to_string())));
        }
        let backend = Arc::new(backend);
        let opts = ServeOptions {
            max_side,
            name: Some("xcua".into()),
            instructions: Some(format!("Launch apps with DISPLAY={d}. Take a screenshot first. Use its pixels even after zoom. Click gives the window focus. Use settle=true after loading.")),
            descriptions: DESCRIPTIONS.iter().map(|(n, t)| (n.to_string(), t.to_string())).collect(),
            version: Some(env!("KMSCUA_BUILD").to_string()),
        };
        let rt = tokio::runtime::Runtime::new()?;
        let served = rt.block_on(async {
            use tokio::signal::unix::{signal, SignalKind};
            let mut term = signal(SignalKind::terminate())?;
            let mut hup = signal(SignalKind::hangup())?;
            let mut int = signal(SignalKind::interrupt())?;
            tokio::select! {
                r = kmscua_mcp::serve_stdio(backend.clone(), opts) => r,
                _ = term.recv() => Ok(()),
                _ = hup.recv() => Ok(()),
                _ = int.recv() => Ok(()),
            }
        });
        // Cut a running hold_key short, give it a moment to let go of the
        // input, release everything; never wait out a 100 s hold.
        backend.shutdown(Duration::from_secs(2));
        rt.shutdown_timeout(Duration::from_secs(1));
        served
    };
    let r = run();
    if display.is_none() {
        xvfb::release(state, me);
    }
    r
}

const DESCRIPTIONS: &[(&str, &str)] = &[
    (
        "screenshot",
        "Take a screenshot of the whole X display, pointer included. The returned image is what subsequent click coordinates are relative to.",
    ),
    (
        "type_text",
        "Type a string of text into the focused window. Any Unicode text works: characters outside the keyboard layout go through a briefly rebound keycode, no clipboard involved.",
    ),
    (
        "get_focused",
        "Which X window has the keyboard (or is active, when a window manager says so): its id, title, class, pid and geometry, read from window properties. It does not read text inside the window; use zoom for that. Nothing here changes the screen.",
    ),
    (
        "switch_display",
        "Restrict screenshots to one monitor (by name as doctor lists them under displays, or \"primary\"), or pass \"all\" to see the whole screen again. Returns a screenshot of the selection; coordinates you pass afterwards are pixels of that screenshot. An Xvfb has one screen, so this matters only on an X server with several RandR monitors.",
    ),
    ("doctor", "Report the X display, its extensions, the capture path, keyboard focus, with what to do about anything missing."),
];

/// An on/off environment variable: unset, empty, 0, false, no, off are off.
fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "0" | "false" | "no" | "off"))
        .unwrap_or(false)
}

fn doctor(state: &State, display: Option<&str>, size: (u32, u32)) -> Result<Out> {
    let mut out = xvfb::status(state);
    let found = match display {
        Some(d) => xvfb::answers(d).then(|| d.to_string()).ok_or_else(|| format!("no X server answers on {d}")),
        None => state.current().ok_or_else(|| "no display running".to_string()),
    };
    let d = match found {
        Ok(d) => d,
        Err(why) => {
            let xvfb_bin = xvfb::on_path("Xvfb");
            let wm = xvfb::find_wm();
            // status already said "display: none"; an explicit one gets its reason.
            if display.is_some() {
                out.push_str(&format!("display: {why}\n"));
            }
            out.push_str(&format!(
                "`xcua up` would start: Xvfb {} at {}x{}\n",
                xvfb_bin.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "(NOT FOUND on PATH: install xvfb)".into()),
                size.0,
                size.1
            ));
            out.push_str("extensions: unknown until `xcua up`\n");
            out.push_str(&format!(
                "window manager for `up --wm auto`: {}\n",
                wm.unwrap_or("none installed (looked for jwm, openbox, fluxbox, icewm, twm)")
            ));
            return Ok(Out::ok(
                out.trim_end(),
                json!({ "ok": true, "display": null, "reason": why, "would_start": { "xvfb": xvfb_bin, "size": format!("{}x{}", size.0, size.1), "extensions": "unknown until up", "wm_auto": wm } }),
            ));
        }
    };
    let b = XBackend::open(&d, env_flag("XCUA_SHM"))?;
    let r = b.doctor_report();
    let s = |k: &str| r[k].as_str().unwrap_or("?").to_string();
    let mut line = |l: String| {
        out.push_str(&l);
        out.push('\n');
    };
    line(format!("using display: {} ({})", s("display"), s("size")));
    if let Some(ext) = r["extensions"].as_object() {
        let list: Vec<String> = ext
            .iter()
            .map(|(k, v)| format!("{k} {}", if v.as_bool() == Some(true) { "yes" } else { "NO" }))
            .collect();
        line(format!("extensions: {}", list.join(", ")));
    }
    line(format!("capture: {}", s("capture")));
    line(format!(
        "window manager: {}",
        if r["window_manager"].as_bool() == Some(true) { "yes (it handles focus)" } else { "none (xcua focuses the clicked window)" }
    ));
    line(format!("spare keycodes: {}", r["spare_keycodes"]));
    line("focus:".into());
    for l in s("focus").lines() {
        line(format!("  {l}"));
    }
    if let Some(notes) = r["notes"].as_array() {
        for n in notes {
            line(format!("note: {}", n.as_str().unwrap_or_default()));
        }
    }
    Ok(Out::ok(out.trim_end(), r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }
}
