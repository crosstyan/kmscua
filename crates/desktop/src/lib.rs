#[cfg(feature = "atspi")]
pub mod atspi;
pub mod backend;
pub mod handedness;
#[cfg(feature = "dbus")]
pub mod layout;
pub mod private_desktop;
pub mod private_host;
pub mod screencopy;
pub mod session;
#[cfg(feature = "wayland-keymap")]
mod wayland_keymap;
#[cfg(feature = "x11")]
pub mod x11;

use std::io::Write;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use kmscua::{Client, Request, Status};

pub use backend::{Backend, BackendInfo, BackendTier};

#[derive(Default)]
struct TypingMap {
    plain: std::collections::HashMap<char, char>,
    chords: std::collections::HashMap<char, String>,
    paste_key: Option<String>,
}

pub fn type_text(c: &dyn Backend, text: &str) -> Result<()> {
    if c.types_unicode() {
        c.call(&Request::Type { text: text.to_string(), delay_ms: None })?;
        return Ok(());
    }
    let map = typing_map()?;
    type_mapped(c, text, map.as_ref(), paste)
}

pub fn type_text_guarded(c: &dyn Backend, text: &str, layout_rev: u64) -> Result<()> {
    type_text_guarded_cancellable(c, text, layout_rev, || false)
}

pub fn type_text_guarded_cancellable(
    c: &dyn Backend,
    text: &str,
    layout_rev: u64,
    is_cancelled: impl Fn() -> bool + Sync,
) -> Result<()> {
    if is_cancelled() {
        bail!("request cancelled");
    }
    let map = if c.types_unicode() { None } else { typing_map()? };
    if is_cancelled() {
        bail!("request cancelled");
    }
    type_text_guarded_impl_cancellable(c, text, layout_rev, map.as_ref(), &is_cancelled, |b, clip, chord| {
        paste_cancellable(b, clip, chord, &is_cancelled)
    })
}

#[cfg(test)]
fn type_text_guarded_impl(
    c: &dyn Backend,
    text: &str,
    layout_rev: u64,
    map: Option<&TypingMap>,
    paste_fn: impl Fn(&dyn Backend, &str, &str) -> Result<()>,
) -> Result<()> {
    type_text_guarded_impl_cancellable(c, text, layout_rev, map, &|| false, paste_fn)
}

fn type_text_guarded_impl_cancellable(
    c: &dyn Backend,
    text: &str,
    layout_rev: u64,
    map: Option<&TypingMap>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    paste_fn: impl Fn(&dyn Backend, &str, &str) -> Result<()>,
) -> Result<()> {
    struct CancelChecked<'a> {
        inner: &'a dyn Backend,
        is_cancelled: &'a (dyn Fn() -> bool + Sync),
    }
    impl Backend for CancelChecked<'_> {
        fn call(&self, req: &Request) -> Result<kmscua::Reply> {
            if (self.is_cancelled)() {
                bail!("request cancelled");
            }
            self.inner.call(req)
        }
        fn types_unicode(&self) -> bool {
            self.inner.types_unicode()
        }
        fn requires_layout_guard(&self) -> bool {
            self.inner.requires_layout_guard()
        }
    }
    let checked = CancelChecked { inner: c, is_cancelled };
    let c: &dyn Backend = &checked;

    if layout_rev == 0 {
        if c.requires_layout_guard() {
            bail!("guarded typing requires a verified nonzero layout_rev");
        }
        if c.types_unicode() {
            c.call(&Request::Type { text: text.to_string(), delay_ms: None })?;
            return Ok(());
        }
        return type_mapped(c, text, map, |backend, clip, chord| {
            if is_cancelled() {
                bail!("request cancelled");
            }
            paste_fn(backend, clip, chord)
        });
    }
    struct Guarded<'a> {
        inner: &'a dyn Backend,
        layout_rev: u64,
    }
    impl Backend for Guarded<'_> {
        fn call(&self, req: &Request) -> Result<kmscua::Reply> {
            match req {
                Request::Type { .. } | Request::KeyCombo { .. } => self
                    .inner
                    .call(&Request::Guarded { layout_rev: self.layout_rev, action: Box::new(req.clone()) }),
                _ => self.inner.call(req),
            }
        }
        fn types_unicode(&self) -> bool {
            self.inner.types_unicode()
        }
        fn requires_layout_guard(&self) -> bool {
            self.inner.requires_layout_guard()
        }
    }
    let guarded = Guarded { inner: c, layout_rev };
    if guarded.types_unicode() {
        guarded.call(&Request::Type { text: text.to_string(), delay_ms: None })?;
        return Ok(());
    }
    // Preflight direct key typing so ASCII/XKB runs never touch the clipboard,
    // and when clipboard paste is required, verify guard/lease state with a
    // zero-character guarded Type BEFORE writing anything to the clipboard.
    if let Ok(requests) = direct_requests(text, map) {
        for req in requests {
            guarded.call(&req)?;
        }
        return Ok(());
    }
    type_mapped(&guarded, text, map, |backend, clip, chord| {
        backend.call(&Request::Type { text: String::new(), delay_ms: None })?;
        if is_cancelled() {
            bail!("request cancelled");
        }
        paste_fn(backend, clip, chord)
    })
}

fn typing_map() -> Result<Option<TypingMap>> {
    #[cfg(feature = "wayland-keymap")]
    return wayland_keymap::query();
    #[cfg(not(feature = "wayland-keymap"))]
    Ok(None)
}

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
    const MAX_TYPE_CHUNK: usize = 512;
    let mut keys = String::new();
    let mut keys_chars = 0usize;
    let mut clipboard = String::new();
    let flush_keys = |keys: &mut String,
                      keys_chars: &mut usize,
                      emit: &mut dyn FnMut(Request) -> Result<()>|
     -> Result<()> {
        if !keys.is_empty() {
            emit(Request::Type { text: std::mem::take(keys), delay_ms: None })?;
            *keys_chars = 0;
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
            keys_chars += 1;
            if keys_chars >= MAX_TYPE_CHUNK {
                flush_keys(&mut keys, &mut keys_chars, &mut emit)?;
            }
        } else if let Some(chord) = map.and_then(|m| m.chords.get(&ch)) {
            flush_keys(&mut keys, &mut keys_chars, &mut emit)?;
            flush_clipboard(&mut clipboard)?;
            emit(Request::KeyCombo { keys: vec![chord.clone()] })?;
        } else {
            flush_keys(&mut keys, &mut keys_chars, &mut emit)?;
            clipboard.push(ch);
        }
    }
    flush_keys(&mut keys, &mut keys_chars, &mut emit)?;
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

#[test]
fn guarded_paste_preflights_before_writing_clipboard() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct GuardedMock {
        current_rev: u64,
        calls: Mutex<Vec<Request>>,
    }
    impl Backend for GuardedMock {
        fn requires_layout_guard(&self) -> bool {
            true
        }
        fn call(&self, req: &Request) -> Result<kmscua::Reply> {
            self.calls.lock().unwrap().push(req.clone());
            match req {
                Request::Guarded { layout_rev, .. } if *layout_rev == self.current_rev => {
                    Ok(kmscua::Reply::ok(serde_json::json!({}), vec![]))
                }
                Request::Guarded { .. } => bail!("stale layout_rev"),
                _ => bail!("expected guarded request"),
            }
        }
    }

    let stale = GuardedMock { current_rev: 9, calls: Mutex::default() };
    let pasted = AtomicUsize::new(0);
    let err = type_text_guarded_impl(&stale, "水彩", 8, None, |_, _, _| {
        pasted.fetch_add(1, Ordering::AcqRel);
        Ok(())
    })
    .unwrap_err();
    assert!(err.to_string().contains("stale"));
    assert_eq!(pasted.load(Ordering::Acquire), 0, "stale guarded call must not clobber clipboard");

    let fresh = GuardedMock { current_rev: 9, calls: Mutex::default() };
    type_text_guarded_impl(&fresh, "hi水彩", 9, None, |b, text, chord| {
        assert_eq!(text, "水彩");
        pasted.fetch_add(1, Ordering::AcqRel);
        b.call(&Request::KeyCombo { keys: vec![chord.into()] })?;
        Ok(())
    })
    .unwrap();
    assert_eq!(pasted.load(Ordering::Acquire), 1);
    let calls = fresh.calls.lock().unwrap();
    assert!(calls.iter().all(|r| matches!(r, Request::Guarded { layout_rev: 9, .. })));

    // Guarded typing with layout_rev=0 fails locally on requires_layout_guard backends.
    let zero_mock = GuardedMock { current_rev: 9, calls: Mutex::default() };
    let err = type_text_guarded_impl(&zero_mock, "hi", 0, None, |_, _, _| Ok(())).unwrap_err();
    assert!(err.to_string().contains("nonzero layout_rev"), "{err}");
    assert!(zero_mock.calls.lock().unwrap().is_empty());

    // Plain public `type_text()` stays unguarded even when requires_layout_guard() is true.
    struct PlainKmsMock(Mutex<Vec<Request>>);
    impl Backend for PlainKmsMock {
        fn requires_layout_guard(&self) -> bool {
            true
        }
        fn types_unicode(&self) -> bool {
            true
        }
        fn call(&self, req: &Request) -> Result<kmscua::Reply> {
            self.0.lock().unwrap().push(req.clone());
            Ok(kmscua::Reply::ok(serde_json::json!({}), vec![]))
        }
    }
    let plain = PlainKmsMock(Mutex::default());
    type_text(&plain, "hello").unwrap();
    assert!(matches!(plain.0.lock().unwrap().as_slice(), [Request::Type { text, .. }] if text == "hello"));

    // Cancelling during the first request of a multi-step guarded typing + paste sequence
    // stops immediately after that single call and never touches the clipboard!
    use std::sync::atomic::AtomicBool;
    struct CancelOnFirstCallMock {
        cancelled: AtomicBool,
        calls: Mutex<Vec<Request>>,
    }
    impl Backend for CancelOnFirstCallMock {
        fn requires_layout_guard(&self) -> bool {
            true
        }
        fn call(&self, req: &Request) -> Result<kmscua::Reply> {
            self.calls.lock().unwrap().push(req.clone());
            self.cancelled.store(true, Ordering::Release);
            Ok(kmscua::Reply::ok(serde_json::json!({}), vec![]))
        }
    }
    let cancel_mock = CancelOnFirstCallMock { cancelled: AtomicBool::new(false), calls: Mutex::default() };
    let cancel_pastes = AtomicUsize::new(0);
    let cancel_err = type_text_guarded_impl_cancellable(
        &cancel_mock,
        "hi水彩",
        9,
        None,
        &|| cancel_mock.cancelled.load(Ordering::Acquire),
        |_, _, _| {
            cancel_pastes.fetch_add(1, Ordering::AcqRel);
            Ok(())
        },
    )
    .unwrap_err();
    assert!(cancel_err.to_string().contains("cancelled"), "{cancel_err}");
    assert_eq!(cancel_mock.calls.lock().unwrap().len(), 1, "must stop after first chunk");
    assert_eq!(cancel_pastes.load(Ordering::Acquire), 0, "cancelled typing must not write clipboard");

    // Cancelling DURING slow clipboard helper discovery OR right before feeding stdin never writes
    // clipboard bytes and reaps any already-spawned helper!
    struct NoopBackend;
    impl Backend for NoopBackend {
        fn call(&self, _req: &Request) -> Result<kmscua::Reply> {
            Ok(kmscua::Reply::ok(serde_json::json!({}), vec![]))
        }
    }
    let cancel_during_lookup = AtomicBool::new(false);
    let err_lookup = paste_with_lookup_cancellable(
        &NoopBackend,
        "secret",
        "ctrl+v",
        &|| cancel_during_lookup.load(Ordering::Acquire),
        || {
            cancel_during_lookup.store(true, Ordering::Release);
            Some(("/bin/cat", &[] as &[&str]))
        },
        || {},
    )
    .unwrap_err();
    assert!(err_lookup.to_string().contains("cancelled"), "{err_lookup}");

    let clip_dir = tempfile::Builder::new().prefix("cua clip space ").tempdir().unwrap();
    let ok_path = clip_dir.path().join("positive out.txt");
    let ok_path_str = ok_path.to_str().unwrap();
    let ok_args = [ok_path_str];
    paste_with_lookup_cancellable(
        &NoopBackend,
        "wrote-ok",
        "ctrl+v",
        &|| false,
        || Some(("/usr/bin/tee", &ok_args)),
        || {},
    )
    .unwrap();
    assert_eq!(std::fs::read(&ok_path).unwrap(), b"wrote-ok");

    let cancel_before_stdin = AtomicBool::new(false);
    let cancel_path = clip_dir.path().join("cancel out.txt");
    std::fs::write(&cancel_path, b"").unwrap();
    let cancel_path_str = cancel_path.to_str().unwrap();
    let cancel_args = [cancel_path_str];
    let err_stdin = paste_with_lookup_cancellable(
        &NoopBackend,
        "must-not-write",
        "ctrl+v",
        &|| cancel_before_stdin.load(Ordering::Acquire),
        || Some(("/usr/bin/tee", &cancel_args)),
        || {
            cancel_before_stdin.store(true, Ordering::Release);
        },
    )
    .unwrap_err();
    assert!(err_stdin.to_string().contains("cancelled"), "{err_stdin}");
    assert!(std::fs::read(&cancel_path).unwrap().is_empty(), "cancelled paste wrote stdin!");
}

fn clipboard() -> Option<(&'static str, &'static [&'static str])> {
    let set = |key| std::env::var_os(key).is_some_and(|v| !v.is_empty());
    if set("WAYLAND_DISPLAY") {
        return which("wl-copy").then_some(("wl-copy", &["--type", "text/plain;charset=utf-8"]));
    }
    if set("DISPLAY") {
        if which("xclip") {
            return Some(("xclip", &["-selection", "clipboard"]));
        }
        if which("xsel") {
            return Some(("xsel", &["--clipboard", "--input"]));
        }
    }
    None
}

fn paste(c: &dyn Backend, text: &str, chord: &str) -> Result<()> {
    paste_cancellable(c, text, chord, &|| false)
}

fn paste_cancellable(
    c: &dyn Backend,
    text: &str,
    chord: &str,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    paste_with_lookup_cancellable(c, text, chord, is_cancelled, clipboard, || {})
}

fn paste_with_lookup_cancellable<'a>(
    c: &dyn Backend,
    text: &str,
    chord: &str,
    is_cancelled: &dyn Fn() -> bool,
    lookup: impl FnOnce() -> Option<(&'a str, &'a [&'a str])>,
    before_stdin_write: impl FnOnce(),
) -> Result<()> {
    if is_cancelled() {
        bail!("request cancelled");
    }
    let (bin, args) = lookup().context("no clipboard helper for the selected display")?;
    if is_cancelled() {
        bail!("request cancelled");
    }
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    before_stdin_write();
    if is_cancelled() {
        drop(child.stdin.take());
        let _ = child.kill();
        let _ = child.wait();
        bail!("request cancelled");
    }
    let sent = child.stdin.take().unwrap().write_all(text.as_bytes());
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("{bin}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    sent?;
    for _ in 0..4 {
        if is_cancelled() {
            bail!("request cancelled");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if is_cancelled() {
        bail!("request cancelled");
    }
    c.call(&Request::KeyCombo { keys: vec![chord.into()] })?;
    Ok(())
}

#[derive(serde::Serialize)]
pub struct Doctor {
    pub backend: &'static str,
    pub tier: u8,
    pub client_build: String,
    pub socket: String,
    pub daemon: Option<Status>,
    pub daemon_error: Option<String>,
    pub clipboard_tool: Option<String>,
    pub can_screenshot: bool,
    pub can_input: bool,
    pub can_paste_unicode: bool,
    pub buttons: Option<handedness::Handedness>,
    pub notes: Vec<String>,
}

fn shell_arg(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/_.:-@+".contains(&b)) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn wake_command_for(sock: &std::path::Path, info: BackendInfo) -> String {
    let path = sock.to_string_lossy();
    if info.id == BackendInfo::VIRTUAL.id {
        if path == backend::VIRTUAL_SOCKET {
            "cua --backend virtual wake".into()
        } else {
            format!("cua --backend {} wake", shell_arg(&format!("virtual:{path}")))
        }
    } else if path == kmscua::DEFAULT_SOCKET {
        "cua --backend kms wake".into()
    } else {
        format!("cua --backend {} wake", shell_arg(&format!("kms:{path}")))
    }
}

pub fn doctor(c: &Client) -> Doctor {
    doctor_with_info(c, c.backend_info())
}

pub(crate) fn doctor_with_info(c: &Client, info: BackendInfo) -> Doctor {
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
    let clipboard_tool = clipboard().map(|(bin, _)| bin.to_owned());
    if clipboard_tool.is_none() {
        notes
            .push("Unicode paste requires WAYLAND_DISPLAY with wl-copy or DISPLAY with xclip or xsel".into());
    }
    if let Some(d) = &daemon {
        let mine = env!("KMSCUA_BUILD_ID");
        if d.build_id.is_empty() {
            notes.push(format!(
                "cuad predates build stamps (cua is {mine}); reinstall and restart it (systemctl restart cuad)"
            ));
        } else if d.build_id != mine && self_replaced() {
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
    if let Some(d) = &daemon {
        if !d.cursor_supported {
            notes.push("cursor plane not readable: screenshots will not show the pointer".into());
        }
        if d.displays.iter().all(|d| !d.active) || d.layout_rev == 0 {
            notes.push(format!(
                "display unverified or blanked (layout_rev=0): try `{}`",
                wake_command_for(c.socket_path(), info)
            ));
        }
        let active = d.displays.iter().filter(|d| d.active).count();
        if active > 1 && d.layout.is_none() {
            let shown =
                d.displays.iter().find(|d| d.desktop.is_some()).map(|d| d.name.as_str()).unwrap_or("?");
            notes.push(format!(
                "{active} active displays but no layout: only {shown} is captured and pointer coordinates are off on every monitor; run `cua layout` (GNOME) to fix both"
            ));
        }
    }
    Doctor {
        backend: info.id,
        tier: info.tier.as_u8(),
        client_build: env!("KMSCUA_BUILD").to_string(),
        socket: c.socket_path().display().to_string(),
        daemon,
        daemon_error,
        can_screenshot: can,
        can_input: can,
        can_paste_unicode: clipboard_tool.is_some(),
        clipboard_tool,
        buttons: None,
        notes,
    }
}

fn self_replaced() -> bool {
    std::fs::read_link("/proc/self/exe").map(|p| p.to_string_lossy().ends_with(" (deleted)")).unwrap_or(false)
}

fn which(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

#[test]
fn doctor_flags_zero_layout_rev_when_dpms_blanking_leaves_cached_display_active() {
    use kmscua::{read_json_frame, write_frame, DisplayInfo, Header, Rect};
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("cuad.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let handle = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_json_frame(&mut stream).unwrap();
            let status = Status {
                layout_rev: 0,
                seat: Some("seat0".into()),
                version: env!("CARGO_PKG_VERSION").into(),
                build_id: env!("KMSCUA_BUILD_ID").into(),
                build: env!("KMSCUA_BUILD").into(),
                uptime_s: 12,
                gpu_driver: Some("nvidia-drm".into()),
                displays: vec![DisplayInfo {
                    name: "DP-1".into(),
                    crtc_id: 1,
                    connector_id: 1,
                    x: 0,
                    y: 0,
                    width: 2560,
                    height: 1440,
                    refresh_hz: 60,
                    active: true,
                    primary: true,
                    desktop: Some(Rect { x: 0, y: 0, width: 2560, height: 1440 }),
                    scale: 1.0,
                }],
                desktop: Rect { x: 0, y: 0, width: 2560, height: 1440 },
                layout: None,
                pointer_device: "kmscua absolute pointer".into(),
                keyboard_device: "kmscua keyboard".into(),
                pen_device: String::new(),
                cursor_supported: true,
                requests_served: 1,
            };
            let header =
                Header { ok: true, error: None, data: serde_json::to_value(status).unwrap(), bytes: 0 };
            write_frame(&mut stream, &serde_json::to_vec(&header).unwrap(), &[]).unwrap();
        }
    });

    let doc = doctor(&Client::new(&sock));
    let expected_kms = format!("`cua --backend kms:{} wake`", sock.display());
    assert!(doc.notes.iter().any(|n| n.contains(&expected_kms)), "{:?}", doc.notes);
    assert!(doc.notes.iter().all(|n| !n.contains("`cua wake`")), "{:?}", doc.notes);

    let vdoc = doctor_with_info(&Client::new(&sock), BackendInfo::VIRTUAL);
    let expected_virt = format!("`cua --backend virtual:{} wake`", sock.display());
    assert!(vdoc.notes.iter().any(|n| n.contains(&expected_virt)), "{:?}", vdoc.notes);
    handle.join().unwrap();

    assert_eq!(
        wake_command_for(std::path::Path::new(kmscua::DEFAULT_SOCKET), BackendInfo::KMS),
        "cua --backend kms wake"
    );
    assert_eq!(
        wake_command_for(std::path::Path::new(backend::VIRTUAL_SOCKET), BackendInfo::VIRTUAL),
        "cua --backend virtual wake"
    );
}
