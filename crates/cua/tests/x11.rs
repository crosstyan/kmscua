use std::process::Child;
use std::time::{Duration, Instant};

use kmscua::{Button, CursorInfo, ImageFormat, Rect, Request, ScreenshotInfo, Status};
use kmscua_desktop::x11::X11;
use kmscua_desktop::Backend;
use std::io::BufRead;
use std::process::{Command, Stdio};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, EventMask, WindowClass};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

struct Xvfb {
    child: Child,
    display: String,
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn xvfb(shm: bool) -> Option<Xvfb> {
    let mut cmd = Command::new("Xvfb");
    cmd.args(["-displayfd", "1", "-nolisten", "tcp", "-noreset", "-screen", "0", "640x480x24"]);
    if !shm {
        cmd.args(["-extension", "MIT-SHM"]);
    }
    let child = match cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        result => result.unwrap(),
    };
    let mut x = Xvfb { child, display: String::new() };
    let mut stream = std::io::BufReader::new(x.child.stdout.take().unwrap());
    stream.read_line(&mut x.display).unwrap();
    x.display = format!(":{}", x.display.trim().parse::<u16>().unwrap());
    Some(x)
}

fn keycode(conn: &RustConnection, sym: u32) -> u8 {
    let first = conn.setup().min_keycode;
    let map =
        conn.get_keyboard_mapping(first, conn.setup().max_keycode - first + 1).unwrap().reply().unwrap();
    first + map.keysyms.chunks(map.keysyms_per_keycode.into()).position(|syms| syms[0] == sym).unwrap() as u8
}

fn shot(b: &X11, max_side: Option<u32>, region: Option<Rect>) -> (ScreenshotInfo, image::RgbaImage) {
    let r = b
        .call(&Request::Screenshot {
            max_side,
            format: ImageFormat::Png,
            quality: None,
            cursor: Some(false),
            region,
        })
        .unwrap();
    let info: ScreenshotInfo = r.data().unwrap();
    (info, image::load_from_memory(&r.payload).unwrap().into_rgba8())
}

fn red_window(display: &str) -> (RustConnection, u32) {
    let (x, y, w, h, color) = (100, 100, 200, 150, 0xff0000);
    let (conn, screen) = RustConnection::connect(Some(display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let win = conn.generate_id().unwrap();
    let mask = EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::FOCUS_CHANGE;
    conn.create_window(
        0,
        win,
        root,
        x,
        y,
        w,
        h,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().background_pixel(color).event_mask(mask),
    )
    .unwrap();
    conn.map_window(win).unwrap();
    conn.flush().unwrap();
    let ok = wait_events(&conn, 1, Duration::from_secs(10), |e| matches!(e, Event::MapNotify(_)));
    assert_eq!(ok.len(), 1, "window never mapped");
    (conn, win)
}

fn wait_events(
    conn: &RustConnection,
    n: usize,
    timeout: Duration,
    want: impl Fn(&Event) -> bool,
) -> Vec<Event> {
    let deadline = Instant::now() + timeout;
    let mut got = Vec::new();
    while Instant::now() < deadline {
        while let Some(e) = conn.poll_for_event().unwrap() {
            if want(&e) {
                got.push(e);
            }
        }
        if got.len() >= n {
            std::thread::sleep(Duration::from_millis(100));
            while let Some(e) = conn.poll_for_event().unwrap() {
                if want(&e) {
                    got.push(e);
                }
            }
            return got;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    got
}

#[test]
fn screenshot_dims_and_status() {
    let Some(x) = xvfb(true) else { return };
    let b = X11::open(&x.display).unwrap();
    let (info, img) = shot(&b, None, None);
    assert_eq!((info.width, info.height, info.scale), (640, 480, 1.0));
    assert_eq!(img.dimensions(), (640, 480));
    let (info, img) = shot(&b, Some(320), None);
    assert_eq!((info.width, info.height), (320, 240));
    assert_eq!((info.source_width, info.source_height, info.scale), (640, 480, 2.0));
    assert_eq!(img.dimensions(), (320, 240));
    let (info, _) = shot(&b, None, Some(Rect { x: 600, y: 470, width: 100, height: 100 }));
    assert_eq!((info.width, info.height, info.origin_x, info.origin_y), (40, 10, 600, 470));

    let s: Status = b.call(&Request::Status).unwrap().data().unwrap();
    assert_eq!((s.desktop.width, s.desktop.height), (640, 480));
    assert!(s.gpu_driver.is_none());
    assert!(!s.displays.is_empty());
    assert_eq!(s.displays[0].desktop, Some(Rect { x: 0, y: 0, width: 640, height: 480 }));
    assert_eq!(s.displays[0].scale, 1.0);
    assert!(!s.build_id.is_empty() && s.build.contains(&s.build_id), "{} / {}", s.build_id, s.build);
    let e = b.call(&Request::SetLayout { monitors: vec![] }).unwrap_err();
    assert!(e.to_string().contains("unsupported"));
}

#[test]
fn capture_requires_shm_and_preserves_colors() {
    for shm in [false, true] {
        let Some(x) = xvfb(shm) else { return };
        if !shm {
            assert!(X11::open(&x.display).is_err());
            continue;
        }
        let (_conn, _win) = red_window(&x.display);
        let b = X11::open(&x.display).unwrap();
        let (_, img) = shot(&b, None, None);
        assert_eq!(img.get_pixel(200, 175).0, [255, 0, 0, 255], "shm={shm}");
        assert_eq!(img.get_pixel(20, 20).0, [0, 0, 0, 255], "shm={shm}");
        assert_eq!(b.sample(None).unwrap(), shot(&b, Some(320), None).1);
        let rect = Some(Rect { x: 150, y: 150, width: 10, height: 10 });
        let (_, img) = shot(&b, None, rect);
        assert_eq!(b.sample(rect).unwrap(), img);
        assert_eq!(img.get_pixel(5, 5).0, [255, 0, 0, 255], "shm={shm} region");
    }
}

#[test]
fn motion_lands_on_the_pixel() {
    let Some(x) = xvfb(true) else { return };
    let b = X11::open(&x.display).unwrap();
    let (conn, screen) = RustConnection::connect(Some(&x.display)).unwrap();
    let root = conn.setup().roots[screen].root;
    for (px, py) in [(300, 200), (0, 0), (639, 479)] {
        b.call(&Request::PointerMove { x: px, y: py }).unwrap();
        let p = conn.query_pointer(root).unwrap().reply().unwrap();
        assert_eq!((p.root_x as i32, p.root_y as i32), (px, py));
        let c: CursorInfo = b.call(&Request::Cursor).unwrap().data().unwrap();
        assert_eq!((c.x + c.hot_x, c.y + c.hot_y), (px, py));
    }
    b.call(&Request::PointerMove { x: 5000, y: -3 }).unwrap();
    let p = conn.query_pointer(root).unwrap().reply().unwrap();
    assert_eq!((p.root_x, p.root_y), (639, 0));
}
#[test]
fn click_focuses_and_typing_reaches_the_window() {
    let Some(x) = xvfb(true) else { return };
    let b = X11::open(&x.display).unwrap();
    let (conn, win) = red_window(&x.display);
    b.call(&Request::Click { x: 200, y: 175, button: Button::Left, count: 1, modifiers: vec![] }).unwrap();
    let focus = conn.get_input_focus().unwrap().reply().unwrap().focus;
    assert_eq!(focus, win, "click did not focus the window under the pointer");
    let presses = wait_events(&conn, 1, Duration::from_secs(5), |e| matches!(e, Event::ButtonPress(_)));
    assert_eq!(presses.len(), 1);

    b.call(&Request::Type { text: "hI".into(), delay_ms: None }).unwrap();
    let keys: Vec<u8> = wait_events(&conn, 3, Duration::from_secs(5), |e| matches!(e, Event::KeyPress(_)))
        .into_iter()
        .filter_map(|e| if let Event::KeyPress(k) = e { Some(k.detail) } else { None })
        .collect();
    let h = keycode(&conn, 0x68);
    let i = keycode(&conn, 0x69);
    let shift = keycode(&conn, xkeysym::key::Shift_L);
    assert_eq!(keys, vec![h, shift, i]);

    let mapping = |c: &RustConnection| {
        let s = c.setup();
        c.get_keyboard_mapping(s.min_keycode, s.max_keycode - s.min_keycode + 1)
            .unwrap()
            .reply()
            .unwrap()
            .keysyms
    };
    let map_before = mapping(&conn);
    kmscua_desktop::type_text(&b, "é铃").unwrap();
    let uni = wait_events(&conn, 2, Duration::from_secs(5), |e| matches!(e, Event::KeyPress(_)));
    assert_eq!(uni.len(), 2, "two key presses for two characters");
    assert_eq!(mapping(&conn), map_before, "spare keycodes were not unbound");

    b.call(&Request::KeyCombo { keys: vec!["ctrl+shift+t".into()] }).unwrap();
    b.call(&Request::Scroll { x: 200, y: 175, dx: 0, dy: 2, modifiers: vec!["shift".into()] }).unwrap();
    let wheel: Vec<u8> =
        wait_events(&conn, 2, Duration::from_secs(5), |e| matches!(e, Event::ButtonPress(_)))
            .into_iter()
            .filter_map(|e| if let Event::ButtonPress(p) = e { Some(p.detail) } else { None })
            .collect();
    assert_eq!(wheel, vec![5, 5]);
    let held = conn.query_keymap().unwrap().reply().unwrap().keys;
    assert!(held.iter().all(|&b| b == 0), "keys left down: {held:?}");

    let focused = b.focused().unwrap().unwrap();
    assert!(focused.contains(&format!("{win:#x}")), "{focused}");
}

#[test]
fn unknown_key_is_an_error_not_ok() {
    let Some(x) = xvfb(true) else { return };
    let b = X11::open(&x.display).unwrap();
    assert!(b.call(&Request::KeyCombo { keys: vec!["ctrl+nosuchkey".into()] }).is_err());
    assert!(b.call(&Request::Type { text: "a\u{7}".into(), delay_ms: None }).is_err());
    assert!(b
        .call(&Request::Screenshot {
            max_side: None,
            format: ImageFormat::Png,
            quality: None,
            cursor: None,
            region: Some(Rect { x: 9000, y: 0, width: 5, height: 5 })
        })
        .is_err());
}

fn mcp(display: &str) -> Mcp {
    mcp_inner(display, false).0
}

fn mcp_with_stderr(display: &str) -> (Mcp, std::process::ChildStderr) {
    let (m, err) = mcp_inner(display, true);
    (m, err.unwrap())
}

fn mcp_inner(display: &str, capture_stderr: bool) -> (Mcp, Option<std::process::ChildStderr>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cua"))
        .env_remove("KMSCUA_PRIVATE")
        .args(["--x11", display, "mcp"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(if capture_stderr { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .spawn()
        .expect("start cua mcp");
    let stdin = child.stdin.take().unwrap();
    let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let stderr = child.stderr.take();
    let mut m = Mcp { child, stdin: Some(stdin), stdout, id: 0 };
    m.rpc("initialize", serde_json::json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}));
    m.notify("notifications/initialized");
    (m, stderr)
}
struct Mcp {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: std::io::BufReader<std::process::ChildStdout>,
    id: u64,
}

impl Mcp {
    fn notify(&mut self, method: &str) {
        use std::io::Write;
        let m = serde_json::json!({"jsonrpc": "2.0", "method": method});
        writeln!(self.stdin.as_mut().unwrap(), "{m}").unwrap();
    }

    fn rpc(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        use std::io::{BufRead, Write};
        self.id += 1;
        let m = serde_json::json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params});
        writeln!(self.stdin.as_mut().unwrap(), "{m}").unwrap();
        loop {
            let mut line = String::new();
            assert!(self.stdout.read_line(&mut line).unwrap() > 0, "cua mcp hung up");
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            if v["id"] == self.id {
                return v;
            }
        }
    }

    fn tool(&mut self, name: &str, args: serde_json::Value) -> String {
        let r = self.rpc("tools/call", serde_json::json!({"name": name, "arguments": args}));
        if let Some(e) = r.get("error") {
            return format!("ERR {e}");
        }
        r["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                c["text"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("<{}>", c["type"].as_str().unwrap_or("?")))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn finish(mut self) {
        drop(self.stdin.take());
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if let Some(st) = self.child.try_wait().unwrap() {
                assert!(st.success(), "cua mcp exited with {st}");
                assert!(
                    std::io::BufRead::fill_buf(&mut self.stdout).unwrap().is_empty(),
                    "unexpected data after MCP shutdown"
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("cua mcp did not exit after stdin closed");
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn failed_request_keeps_an_earlier_held_button() {
    let Some(x) = xvfb(true) else { return };
    let b = X11::open(&x.display).unwrap();
    let (conn, screen) = RustConnection::connect(Some(&x.display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let button1 =
        |c: &RustConnection| u16::from(c.query_pointer(root).unwrap().reply().unwrap().mask) & 0x100 != 0;
    b.call(&Request::PointerMove { x: 50, y: 50 }).unwrap();
    b.call(&Request::PointerButton { button: Button::Left, down: true }).unwrap();
    assert!(button1(&conn));
    assert!(b.call(&Request::KeyCombo { keys: vec!["ctrl+nosuchkey".into()] }).is_err());
    assert!(b.call(&Request::Type { text: "ab\u{7}".into(), delay_ms: None }).is_err());
    assert!(b
        .call(&Request::Click { x: 5, y: 4, button: Button::Left, count: 1, modifiers: vec!["shift".into()] })
        .is_err());
    assert!(button1(&conn), "a failed request released the held button");
    assert!(conn.query_keymap().unwrap().reply().unwrap().keys.iter().all(|&k| k == 0));
    b.call(&Request::PointerButton { button: Button::Left, down: false }).unwrap();
    assert!(!button1(&conn));
}

#[test]
fn shutdown_cancels_a_hold() {
    let Some(x) = xvfb(true) else { return };
    let b = std::sync::Arc::new(X11::open(&x.display).unwrap());
    let b2 = b.clone();
    let t0 = Instant::now();
    let hold =
        std::thread::spawn(move || b2.call(&Request::KeyHold { keys: vec!["shift".into()], seconds: 30.0 }));
    std::thread::sleep(Duration::from_millis(300));
    b.shutdown();
    let r = hold.join().unwrap();
    assert!(r.is_err(), "hold was not cancelled");
    assert!(t0.elapsed() < Duration::from_secs(10), "shutdown waited {:?} (the hold was 30 s)", t0.elapsed());
    let (conn, _) = RustConnection::connect(Some(&x.display)).unwrap();
    let keys = conn.query_keymap().unwrap().reply().unwrap().keys;
    assert!(keys.iter().all(|&k| k == 0), "keys left down: {keys:?}");
}

#[test]
fn click_does_not_focus_override_redirect() {
    let Some(x) = xvfb(true) else { return };
    let b = X11::open(&x.display).unwrap();
    let (conn, win) = red_window(&x.display);
    b.call(&Request::Click { x: 200, y: 175, button: Button::Left, count: 1, modifiers: vec![] }).unwrap();
    assert_eq!(conn.get_input_focus().unwrap().reply().unwrap().focus, win);
    let root = conn.setup().roots[0].root;
    let menu = conn.generate_id().unwrap();
    conn.create_window(
        0,
        menu,
        root,
        400,
        300,
        100,
        100,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().background_pixel(0x00ff00).override_redirect(1),
    )
    .unwrap();
    conn.map_window(menu).unwrap();
    conn.get_input_focus().unwrap().reply().unwrap();
    b.call(&Request::Click { x: 450, y: 350, button: Button::Left, count: 1, modifiers: vec![] }).unwrap();
    assert_eq!(
        conn.get_input_focus().unwrap().reply().unwrap().focus,
        win,
        "focus went to the override-redirect window"
    );
}

#[test]
fn mcp_maps_clicks_from_the_last_screenshot_and_types_into_that_window() {
    use serde_json::json;
    let Some(x) = xvfb(true) else { return };
    let (conn, win) = red_window(&x.display);
    let mut m = mcp(&x.display);
    let list = m.rpc("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let has = |name: &str| tools.iter().any(|t| t["name"] == name);
    assert!(has("click") && has("type_text") && !has("pen_stroke"));
    assert_eq!(m.tool("screenshot", json!({"max_side":320})), "<image>");
    assert_eq!(m.tool("click", json!({"x":100, "y":88})), "OK");
    assert_eq!(conn.get_input_focus().unwrap().reply().unwrap().focus, win, "click did not focus the window");
    let press = wait_events(&conn, 1, Duration::from_secs(5), |e| matches!(e, Event::ButtonPress(_)));
    match press.first() {
        Some(Event::ButtonPress(p)) => {
            assert_eq!((p.root_x, p.root_y), (200, 176), "click not mapped through the view")
        }
        other => panic!("no ButtonPress: {other:?}"),
    }
    assert_eq!(m.tool("type_text", json!({"text":"hI"})), "OK");
    let keys: Vec<u8> = wait_events(&conn, 3, Duration::from_secs(5), |e| matches!(e, Event::KeyPress(_)))
        .into_iter()
        .filter_map(|e| if let Event::KeyPress(k) = e { Some(k.detail) } else { None })
        .collect();
    let (h, i, shift) = (keycode(&conn, 0x68), keycode(&conn, 0x69), keycode(&conn, xkeysym::key::Shift_L));
    assert_eq!(keys, vec![h, shift, i]);
    m.finish();
}

#[test]
fn teardown_only_releases_buttons_owned_by_this_client() {
    let Some(x) = xvfb(true) else { return };
    let peer = X11::open(&x.display).unwrap();
    let button = |button, down| Request::PointerButton { button, down };
    peer.call(&button(Button::Right, true)).unwrap();
    {
        let agent = X11::open(&x.display).unwrap();
        agent.call(&button(Button::Left, true)).unwrap();
    }
    let (conn, screen) = RustConnection::connect(Some(&x.display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let mask = u16::from(conn.query_pointer(root).unwrap().reply().unwrap().mask);
    peer.call(&button(Button::Right, false)).unwrap();
    assert_eq!(mask & 0x500, 0x400);
}

#[test]
fn display_loss_is_terminal() {
    let Some(mut x) = xvfb(true) else { return };
    let session = X11::open(&x.display).unwrap();
    x.child.kill().unwrap();
    x.child.wait().unwrap();
    assert!(session.call(&Request::Status).is_err());
    assert!(session.call(&Request::PointerMove { x: 0, y: 0 }).is_err());
}

#[test]
fn input_idle_and_guarded_requests_validate_state() {
    let Some(x) = xvfb(true) else { return };
    let b = X11::open(&x.display).unwrap();
    b.call(&Request::InputIdle).unwrap();
    b.call(&Request::Guarded { layout_rev: 0, action: Box::new(Request::PointerMove { x: 10, y: 20 }) })
        .unwrap();
    assert!(b
        .call(&Request::Guarded { layout_rev: 1, action: Box::new(Request::PointerMove { x: 10, y: 20 }) })
        .is_err());
    b.call(&Request::PointerButton { button: Button::Left, down: true }).unwrap();
    assert!(b.call(&Request::InputIdle).is_err());
    // Manual drag: Guarded(PointerMove) is allowed while button is held (preserving layout_rev check).
    b.call(&Request::Guarded { layout_rev: 0, action: Box::new(Request::PointerMove { x: 20, y: 30 }) })
        .unwrap();
    assert!(b
        .call(&Request::Guarded { layout_rev: 1, action: Box::new(Request::PointerMove { x: 20, y: 30 }) })
        .is_err());
    // Guarded(Click) must still fail while a button is held.
    assert!(b
        .call(&Request::Guarded {
            layout_rev: 0,
            action: Box::new(Request::Click {
                x: 20,
                y: 30,
                button: Button::Left,
                count: 1,
                modifiers: vec![],
            }),
        })
        .is_err());
    // ReleaseAll releases held controls and restores InputIdle.
    b.call(&Request::ReleaseAll).unwrap();
    b.call(&Request::InputIdle).unwrap();
}

#[test]
fn paused_xvfb_left_mouse_down_shutdown_is_bounded_and_reports_unconfirmed_release() {
    use std::io::{Read, Write};
    let Some(x) = xvfb(true) else { return };
    let xvfb_pid = x.child.id();
    let send_sig = |sig: &str, pid: u32| {
        let status = Command::new("kill").args([sig, &pid.to_string()]).status().expect("invoke kill");
        assert!(status.success(), "kill {sig} {pid} failed");
    };
    struct ResumeGuard(u32);
    impl Drop for ResumeGuard {
        fn drop(&mut self) {
            let _ = Command::new("kill").args(["-CONT", &self.0.to_string()]).status();
        }
    }

    let (mut m, mut stderr_pipe) = mcp_with_stderr(&x.display);
    let mcp_pid = m.child.id();
    let _resume = ResumeGuard(xvfb_pid);
    send_sig("-STOP", xvfb_pid);

    // Dispatch left_mouse_down while Xvfb is paused so the X11 round-trip stalls.
    // Note: if a press was already confirmed BEFORE Xvfb paused and the client exits while
    // Xvfb stays paused, Xorg may close the dead client socket before draining queued release
    // bytes; MCP therefore reports exit code 1 + a release diagnostic rather than claiming clean release.
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "tools/call",
        "params": {"name": "left_mouse_down", "arguments": {}}
    });
    writeln!(m.stdin.as_mut().unwrap(), "{req}").unwrap();
    m.stdin.as_mut().unwrap().flush().unwrap();
    std::thread::sleep(Duration::from_millis(150));

    // Send SIGTERM and close stdin BEFORE resuming Xvfb: MCP must exit promptly with code 1 + diagnostic.
    let t0 = Instant::now();
    send_sig("-TERM", mcp_pid);
    drop(m.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut exit_status = None;
    while Instant::now() < deadline {
        if let Some(st) = m.child.try_wait().unwrap() {
            exit_status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let st = exit_status.expect("cua mcp hung on SIGTERM with paused Xvfb");
    let mut stderr = String::new();
    let _ = stderr_pipe.read_to_string(&mut stderr);
    assert_eq!(st.code(), Some(1), "expected exit code 1 for unconfirmed release, got {st}; stderr={stderr}");
    assert!(
        stderr.contains("failed to release held Left button") && stderr.contains("timed out"),
        "expected unconfirmed-release diagnostic on stderr, got: {stderr}"
    );
    assert!(t0.elapsed() < Duration::from_secs(4), "shutdown took {:?}", t0.elapsed());

    // Resume Xvfb and verify button 1 is clear and Xvfb is responsive.
    drop(_resume);
    let (conn, screen) = RustConnection::connect(Some(&x.display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let wait_released = |label: &str| {
        let end = Instant::now() + Duration::from_secs(1);
        loop {
            let mask = u16::from(conn.query_pointer(root).unwrap().reply().unwrap().mask);
            if mask & 0x100 == 0 {
                return;
            }
            assert!(Instant::now() < end, "button 1 remained stuck down ({label}): mask={mask:#x}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait_released("after mcp exit + resume");

    // Verify `X11::call_timeout` bounds a release while paused and delivers it in order while the socket stays open.
    let raw = X11::open(&x.display).unwrap();
    raw.call(&Request::PointerButton { button: Button::Left, down: true }).unwrap();
    assert_ne!(u16::from(conn.query_pointer(root).unwrap().reply().unwrap().mask) & 0x100, 0);
    let _resume2 = ResumeGuard(xvfb_pid);
    send_sig("-STOP", xvfb_pid);
    let t_up = Instant::now();
    let up_err = raw
        .call_timeout(
            &Request::PointerButton { button: Button::Left, down: false },
            Duration::from_millis(200),
        )
        .unwrap_err();
    assert!(format!("{up_err:#}").contains("timed out"), "{up_err:#}");
    assert!(t_up.elapsed() < Duration::from_secs(1), "call_timeout took {:?}", t_up.elapsed());
    drop(_resume2);
    wait_released("after bounded X11 release + resume");
    raw.call(&Request::Status).unwrap();
    drop(raw);

    // Verify overlapping `call_timeout` calls on paused Xvfb do NOT clobber each other's deadlines.
    let shared = std::sync::Arc::new(X11::open(&x.display).unwrap());
    let _resume3 = ResumeGuard(xvfb_pid);
    send_sig("-STOP", xvfb_pid);
    let s1 = shared.clone();
    let s2 = shared.clone();
    let t_ov = Instant::now();
    let h1 = std::thread::spawn(move || {
        s1.call_timeout(
            &Request::PointerButton { button: Button::Left, down: true },
            Duration::from_millis(200),
        )
    });
    std::thread::sleep(Duration::from_millis(50));
    let h2 = std::thread::spawn(move || {
        s2.call_timeout(
            &Request::PointerButton { button: Button::Left, down: false },
            Duration::from_millis(300),
        )
    });
    assert!(h1.join().unwrap().is_err());
    assert!(h2.join().unwrap().is_err());
    assert!(
        t_ov.elapsed() < Duration::from_millis(900),
        "overlapping timeouts waited too long before SIGCONT: {:?}",
        t_ov.elapsed()
    );
    drop(_resume3);
    wait_released("after overlapping paused timeouts + resume");
    shared.call(&Request::Status).unwrap();
    drop(shared);

    // Also verify raw X11 Drop with a held button is bounded when Xvfb is paused.
    let raw2 = X11::open(&x.display).unwrap();
    raw2.call(&Request::PointerButton { button: Button::Left, down: true }).unwrap();
    let _resume4 = ResumeGuard(xvfb_pid);
    send_sig("-STOP", xvfb_pid);
    let t_drop = Instant::now();
    drop(raw2);
    assert!(
        t_drop.elapsed() < Duration::from_secs(2),
        "X11 Drop hung on paused Xvfb: {:?}",
        t_drop.elapsed()
    );
    drop(_resume4);
}

#[test]
fn left_mouse_down_plus_hold_key_sigterm_releases_both_button_and_ctrl() {
    use std::io::Write;
    let Some(x) = xvfb(true) else { return };
    let mut m = mcp(&x.display);
    let mcp_pid = m.child.id();

    // Press left button, confirm it is down, then start a 5s Ctrl hold.
    assert_eq!(m.tool("left_mouse_down", serde_json::json!({})), "OK");
    let (conn, screen) = RustConnection::connect(Some(&x.display)).unwrap();
    let root = conn.setup().roots[screen].root;
    assert_ne!(u16::from(conn.query_pointer(root).unwrap().reply().unwrap().mask) & 0x100, 0);

    let hold_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 77,
        "method": "tools/call",
        "params": {"name": "hold_key", "arguments": {"text": "ctrl", "duration": 5.0}}
    });
    writeln!(m.stdin.as_mut().unwrap(), "{hold_req}").unwrap();
    m.stdin.as_mut().unwrap().flush().unwrap();

    // Wait until Ctrl is actually down on the X server before sending SIGTERM + EOF.
    let ctrl_down_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < ctrl_down_deadline {
        if conn.query_keymap().unwrap().reply().unwrap().keys.iter().any(|&k| k != 0) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        conn.query_keymap().unwrap().reply().unwrap().keys.iter().any(|&k| k != 0),
        "ctrl never went down before SIGTERM"
    );

    let t0 = Instant::now();
    let status = Command::new("kill").args(["-TERM", &mcp_pid.to_string()]).status().unwrap();
    assert!(status.success());
    drop(m.stdin.take());
    let exit_deadline = Instant::now() + Duration::from_secs(3);
    let mut exit_status = None;
    while Instant::now() < exit_deadline {
        if let Some(st) = m.child.try_wait().unwrap() {
            exit_status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let st = exit_status.expect("cua mcp hung during left_mouse_down + hold_key SIGTERM");
    assert!(st.success(), "expected clean exit 0 on responsive Xvfb, got {st}");
    assert!(t0.elapsed() < Duration::from_secs(2), "shutdown took {:?}", t0.elapsed());

    let mask = u16::from(conn.query_pointer(root).unwrap().reply().unwrap().mask);
    let keys = conn.query_keymap().unwrap().reply().unwrap().keys;
    assert_eq!(mask & 0x100, 0, "button 1 left stuck down: mask={mask:#x}");
    assert!(keys.iter().all(|&k| k == 0), "ctrl key left stuck down: {keys:?}");
}

#[test]
fn timed_out_hold_releases_key_and_allows_followup_status() {
    let Some(x) = xvfb(true) else { return };
    let b = X11::open(&x.display).unwrap();
    let t0 = Instant::now();
    let err = b
        .call_timeout(
            &Request::KeyHold { keys: vec!["ctrl".into()], seconds: 2.0 },
            Duration::from_millis(150),
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("timed out"), "{err:#}");
    assert!(t0.elapsed() < Duration::from_secs(1), "timed-out hold took {:?}", t0.elapsed());

    // Ctrl must have been released cleanly using a fresh cleanup budget, and untimed Status must work immediately.
    let (conn, _) = RustConnection::connect(Some(&x.display)).unwrap();
    let keys = conn.query_keymap().unwrap().reply().unwrap().keys;
    assert!(keys.iter().all(|&k| k == 0), "ctrl left down after expired call_timeout: {keys:?}");
    let t_status = Instant::now();
    b.call(&Request::Status).unwrap();
    assert!(
        t_status.elapsed() < Duration::from_millis(500),
        "follow-up Status stalled: {:?}",
        t_status.elapsed()
    );
}

#[test]
fn short_timeout_remapped_key_restores_keymap_preserves_button_and_keeps_connection_alive() {
    let Some(x) = xvfb(true) else { return };
    let b = X11::open(&x.display).unwrap();
    let (conn, screen) = RustConnection::connect(Some(&x.display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let min_kc = conn.setup().min_keycode;
    let count = conn.setup().max_keycode - min_kc + 1;
    let orig_map = conn.get_keyboard_mapping(min_kc, count).unwrap().reply().unwrap().keysyms;

    // Hold Button 1 down, then run a short remapped KeyHold("Ω") under a tight 65ms call_timeout
    // whose 40ms unbind() sleep crosses the original action deadline.
    b.call(&Request::PointerButton { button: Button::Left, down: true }).unwrap();
    assert_ne!(u16::from(conn.query_pointer(root).unwrap().reply().unwrap().mask) & 0x100, 0);
    b.call_timeout(&Request::KeyHold { keys: vec!["Ω".into()], seconds: 0.01 }, Duration::from_millis(65))
        .unwrap();

    // Also exercise tight call_timeout on Request::Type("Ω", 5ms) where unbind() completes inside
    // dispatch before input()'s final focus-sync release_from().
    b.call_timeout(&Request::Type { text: "Ω".into(), delay_ms: Some(5) }, Duration::from_millis(85))
        .unwrap();

    // Original keymap must be restored, no keys stuck down, Button 1 still held until explicit
    // release, and follow-up untimed Status must succeed (connection NOT retired during cleanup).
    let after_map = conn.get_keyboard_mapping(min_kc, count).unwrap().reply().unwrap().keysyms;
    assert_eq!(after_map, orig_map, "temporary remapped keysym was left installed");
    let keys = conn.query_keymap().unwrap().reply().unwrap().keys;
    assert!(keys.iter().all(|&k| k == 0), "remapped key remained pressed: {keys:?}");
    assert_ne!(
        u16::from(conn.query_pointer(root).unwrap().reply().unwrap().mask) & 0x100,
        0,
        "button 1 should still be held before explicit release"
    );
    b.call(&Request::PointerButton { button: Button::Left, down: false }).unwrap();
    assert_eq!(u16::from(conn.query_pointer(root).unwrap().reply().unwrap().mask) & 0x100, 0);
    b.call(&Request::Status).unwrap();
}
