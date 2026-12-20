//! kmscua's client layer as a library: the MCP server shaped like the tools
//! Claude models were trained on, the recording readers, and the
//! [`Backend`] seam that lets something other than cuad answer the requests.
//!
//! `cua` serves it with a [`kmscua_proto::Client`]; another crate builds its
//! own [`Backend`] and calls [`serve_stdio`].

#[cfg(feature = "atspi")]
pub mod atspi;
pub mod backend;
pub mod handedness;
#[cfg(feature = "dbus")]
pub mod layout;
pub mod libexec;
pub mod mcp;
pub mod private_desktop;
pub mod session;
pub mod stills;
pub mod video;
#[cfg(feature = "wayland-keymap")]
mod wayland_keymap;

use std::io::Write;
use std::process::{Command, Stdio};

use anyhow::{bail, Result};
use kmscua_proto::{Client, Request, Status};

pub use backend::Backend;
pub use kmscua_proto as proto;
pub use mcp::{serve_stdio, CuaServer, ServeOptions};

/// The virtual keyboard's physical keys, expressed in cuad's US vocabulary.
/// A character missing from the map needs a clipboard paste.
#[derive(Default)]
struct TypingMap {
    plain: std::collections::HashMap<char, char>,
    chords: std::collections::HashMap<char, String>,
    paste_key: Option<String>,
}

/// Type through the Wayland session's keyboard layout when available, falling
/// back to the daemon's US layout otherwise. Paste unmappable runs with Ctrl+V.
/// A backend that [types Unicode](Backend::types_unicode) gets the whole
/// text in one request.
pub fn type_text(c: &dyn Backend, text: &str) -> Result<()> {
    if c.types_unicode() {
        c.call(&Request::Type {
            text: text.to_string(),
            delay_ms: None,
        })?;
        return Ok(());
    }
    let map = typing_map()?;
    type_mapped(c, text, map.as_ref(), paste)
}

fn typing_map() -> Result<Option<TypingMap>> {
    #[cfg(feature = "wayland-keymap")]
    return wayland_keymap::query();
    #[cfg(not(feature = "wayland-keymap"))]
    Ok(None)
}

/// Prepare the complete sequence for guarded typing. The caller can recheck
/// focus and cancellation before each dispatch. Never touches the clipboard.
pub fn type_text_direct(text: &str) -> Result<Vec<Request>> {
    direct_requests(text, typing_map()?.as_ref())
}

fn direct_requests(text: &str, map: Option<&TypingMap>) -> Result<Vec<Request>> {
    let mut requests = Vec::new();
    plan_text(
        text,
        map,
        |req| {
            requests.push(req);
            Ok(())
        },
        |_, _| bail!("text cannot be typed without the clipboard"),
    )?;
    Ok(requests)
}

fn type_mapped(
    c: &dyn Backend,
    text: &str,
    map: Option<&TypingMap>,
    paste: impl Fn(&dyn Backend, &str, &str) -> Result<()>,
) -> Result<()> {
    plan_text(text, map, |req| c.call(&req).map(drop), |s, key| paste(c, s, key))
}

fn plan_text(
    text: &str,
    map: Option<&TypingMap>,
    mut emit: impl FnMut(Request) -> Result<()>,
    paste: impl Fn(&str, &str) -> Result<()>,
) -> Result<()> {
    // Don't emit a prefix if a later character would invoke an unknown
    // shortcut or feed an unsupported control byte to the clipboard.
    if text.chars().any(|ch| ch.is_ascii_control() && !matches!(ch, '\n' | '\t')) {
        bail!("unsupported control character in text");
    }
    let paste_key = match map {
        None => Some("ctrl+v"),
        Some(m) => m.paste_key.as_deref(),
    };
    if let Some(m) = map.filter(|_| paste_key.is_none()) {
        if text.chars().any(|ch| !m.plain.contains_key(&ch) && !m.chords.contains_key(&ch)) {
            bail!("cannot determine paste shortcut across Wayland keyboard groups");
        }
    }
    let mut keys = String::new();
    let mut clipboard = String::new();
    let flush_keys = |keys: &mut String, emit: &mut dyn FnMut(Request) -> Result<()>| -> Result<()> {
        if !keys.is_empty() {
            emit(Request::Type { text: std::mem::take(keys), delay_ms: None })?;
        }
        Ok(())
    };
    let flush_clipboard = |clipboard: &mut String| -> Result<()> {
        if let Some(chord) = paste_key {
            if !clipboard.is_empty() {
                paste(clipboard, chord)?;
                clipboard.clear();
            }
        }
        Ok(())
    };
    for ch in text.chars() {
        let physical = match map {
            Some(m) => m.plain.get(&ch).copied(),
            None => ch.is_ascii().then_some(ch),
        };
        if let Some(key) = physical {
            flush_clipboard(&mut clipboard)?;
            keys.push(key);
        } else if let Some(chord) = map.and_then(|m| m.chords.get(&ch)) {
            flush_keys(&mut keys, &mut emit)?;
            flush_clipboard(&mut clipboard)?;
            emit(Request::KeyCombo { keys: vec![chord.clone()] })?;
        } else {
            flush_keys(&mut keys, &mut emit)?;
            clipboard.push(ch);
        }
    }
    flush_keys(&mut keys, &mut emit)?;
    flush_clipboard(&mut clipboard)
}

#[test]
fn direct_typing_prepares_every_key_or_rejects_the_whole_string() {
    let map = TypingMap {
        plain: [('a', 'q')].into(),
        chords: [('@', "altgr+q".into())].into(),
        paste_key: Some("ctrl+v".into()),
    };
    let plan = direct_requests("a@", Some(&map)).unwrap();
    assert!(matches!(&plan[0], Request::Type { text, .. } if text == "q"));
    assert!(matches!(&plan[1], Request::KeyCombo { keys } if keys == &["altgr+q"]));
    assert!(direct_requests("a@b", Some(&map)).is_err());
    assert!(direct_requests("a👍", None).is_err());
    assert!(direct_requests("a\0", None).is_err());
}

fn paste(c: &dyn Backend, text: &str, chord: &str) -> Result<()> {
    let env = session::hydrate();
    let tried: &[(&str, &[&str])] = &[
        ("wl-copy", &["--type", "text/plain;charset=utf-8"]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    let mut last = None;
    for (bin, args) in tried {
        match Command::new(bin)
            .args(*args)
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(mut child) => {
                child.stdin.take().unwrap().write_all(text.as_bytes())?;
                let out = child.wait_with_output()?;
                if out.status.success() {
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    c.call(&Request::KeyCombo {
                        keys: vec![chord.into()],
                    })?;
                    return Ok(());
                }
                last = Some(format!("{bin}: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
            Err(e) => last = Some(format!("{bin}: {e}")),
        }
    }
    bail!(
        "cannot paste text outside the keyboard layout: no working clipboard tool ({}); install wl-clipboard or xclip",
        last.unwrap_or_default()
    )
}

#[derive(serde::Serialize)]
pub struct Doctor {
    /// This `cua` binary's build, as `cua --version` prints it. The
    /// daemon's own is under `daemon.build`.
    pub client_build: String,
    pub socket: String,
    pub daemon: Option<Status>,
    pub daemon_error: Option<String>,
    pub session_env: std::collections::HashMap<String, String>,
    pub clipboard_tool: Option<String>,
    pub can_screenshot: bool,
    pub can_input: bool,
    pub can_paste_unicode: bool,
    pub can_record: bool,
    pub record_codec: Option<String>,
    pub ffmpeg: bool,
    /// Whether the primary button is the physical right one; filled by the
    /// callers, which have a runtime to ask the compositor from.
    pub buttons: Option<handedness::Handedness>,
    pub notes: Vec<String>,
}

pub fn doctor(c: &Client) -> Doctor {
    let mut notes = Vec::new();
    let (daemon, daemon_error) = match c.call(&Request::Status).and_then(|r| r.data::<Status>()) {
        Ok(s) => (Some(s), None),
        Err(e) => {
            notes.push(format!(
                "cuad unreachable at {}: start it (systemctl start cuad) and make sure this user is in the socket group",
                c.socket_path().display()
            ));
            (None, Some(format!("{e:#}")))
        }
    };
    let session_env = session::hydrate();
    if !session_env.contains_key("WAYLAND_DISPLAY") && !session_env.contains_key("DISPLAY") {
        notes.push("no graphical session found for this uid; clipboard paste and AT-SPI are unavailable, screenshots and input still work".into());
    }
    let clipboard_tool = ["wl-copy", "xclip", "xsel"]
        .iter()
        .find(|b| which(b))
        .map(|s| s.to_string());
    if clipboard_tool.is_none() {
        notes.push("no clipboard tool: characters outside the keyboard layout cannot be pasted (apt install wl-clipboard)".into());
    }
    if let Some(d) = &daemon {
        let mine = env!("KMSCUA_BUILD_ID");
        if d.build_id.is_empty() {
            notes.push(format!(
                "cuad predates build stamps (cua is {mine}); reinstall and restart it (systemctl restart cuad)"
            ));
        } else if d.build_id != mine && self_replaced() {
            // Installing swaps the file under a running `cua mcp`; the stale
            // side is this process, not the daemon.
            notes.push(format!(
                "this cua process is build {mine} but a newer cua has been installed over it (cuad is {}); restart the MCP server (Claude Code: /mcp, reconnect kmscua)",
                d.build_id
            ));
        } else if d.build_id != mine {
            notes.push(format!(
                "cua is build {mine} but cuad is {}: a different build is running; restart it after installing (systemctl restart cuad)",
                d.build_id
            ));
        }
    }
    let can = daemon.is_some();
    let ffmpeg = video::have_ffmpeg();
    let record_codec = daemon.as_ref().and_then(|d| d.record_codec.clone());
    let can_record = matches!(record_codec.as_deref(), Some(c) if c != "detecting");
    if let Some(d) = &daemon {
        match d.record_codec.as_deref() {
            None => notes.push("recording unavailable: no GStreamer H.264 encoder (apt install gstreamer1.0-plugins-good gstreamer1.0-plugins-ugly, or the NVIDIA plugins)".into()),
            Some("detecting") => notes.push("encoder detection still running; retry doctor in a few seconds".into()),
            _ => {}
        }
        if !ffmpeg {
            notes.push("ffmpeg missing: recordings work but contact sheets and frame extraction do not (apt install ffmpeg)".into());
        }
        if !d.cursor_supported {
            notes.push("cursor plane not readable: screenshots will not show the pointer".into());
        }
        if d.displays.iter().all(|d| !d.active) {
            notes.push("no active display: outputs are blanked, try `cua wake`".into());
        }
        let active = d.displays.iter().filter(|d| d.active).count();
        if active > 1 && d.layout.is_none() {
            let shown = d.displays.iter().find(|d| d.desktop.is_some()).map(|d| d.name.as_str()).unwrap_or("?");
            notes.push(format!(
                "{active} active displays but no layout: only {shown} is captured and pointer coordinates are off on every monitor; run `cua layout` (GNOME) to fix both"
            ));
        }
    }
    Doctor {
        client_build: env!("KMSCUA_BUILD").to_string(),
        socket: c.socket_path().display().to_string(),
        daemon,
        daemon_error,
        can_screenshot: can,
        can_input: can,
        can_paste_unicode: clipboard_tool.is_some()
            && (session_env.contains_key("WAYLAND_DISPLAY") || session_env.contains_key("DISPLAY")),
        can_record,
        record_codec,
        ffmpeg,
        clipboard_tool,
        session_env,
        buttons: None,
        notes,
    }
}

/// The binary this process runs from has been replaced or removed on disk.
fn self_replaced() -> bool {
    std::fs::read_link("/proc/self/exe")
        .map(|p| p.to_string_lossy().ends_with(" (deleted)"))
        .unwrap_or(false)
}

fn which(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| {
            std::env::split_paths(&p).any(|d| d.join(bin).is_file())
        })
        .unwrap_or(false)
}
