use super::*;
use kmscua::{Header, Reply};
use serde_json::{json, Value};

pub(super) const SIDE: Rect = Rect { x: 256, y: 24, width: 160, height: 96 };

pub(super) struct Desktop {
    pen: bool,
    guarded: bool,
    pub(super) fail_frame: std::sync::atomic::AtomicBool,
    pub(super) layout_rev: std::sync::atomic::AtomicU64,
    pub(super) held_button: std::sync::atomic::AtomicBool,
    calls: Mutex<Vec<Request>>,
}

impl Desktop {
    pub(super) fn take(&self) -> Vec<Request> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl Backend for Desktop {
    fn handedness(&self) -> Option<Handedness> {
        Some(Handedness::normal("mock desktop"))
    }

    fn types_unicode(&self) -> bool {
        true
    }

    fn supports_pen(&self) -> bool {
        self.pen
    }

    fn requires_layout_guard(&self) -> bool {
        self.guarded
    }

    fn call(&self, req: &Request) -> anyhow::Result<Reply> {
        use std::sync::atomic::Ordering;

        self.calls.lock().unwrap().push(req.clone());
        let mut payload = Vec::new();
        let data = match req {
            Request::Status => {
                let rev = self.layout_rev.load(Ordering::Acquire);
                json!({
                    "layout_rev": rev,
                    "version": "test", "uptime_s": 0, "requests_served": 0,
                    "pointer_device": "mouse", "keyboard_device": "keyboard",
                    "pen_device": if self.pen { "stylus" } else { "" }, "cursor_supported": true,
                    "desktop": {"x":0,"y":0,"width":416,"height":160},
                    "displays": [{
                        "name":"HDMI-A-1", "crtc_id":1, "connector_id":2, "active":true, "primary":true,
                        "x":0, "y":0, "width":320, "height":192, "refresh_hz":60,
                        "desktop":SIDE, "scale":2.0
                    }]
                })
            }
            Request::Screenshot { region, max_side, .. } => {
                anyhow::ensure!(!self.fail_frame.swap(false, Ordering::Relaxed), "capture failed");
                let rev = self.layout_rev.load(Ordering::Acquire);
                let r = region.unwrap_or(Rect { x: 0, y: 0, width: 416, height: 160 });
                let scale = r.width.div_ceil(max_side.unwrap_or(r.width));
                let (w, h) = (r.width / scale, r.height / scale);
                image::RgbaImage::new(w, h)
                    .write_to(&mut std::io::Cursor::new(&mut payload), image::ImageFormat::Png)?;
                json!({
                    "origin_x":r.x, "origin_y":r.y, "width":w, "height":h,
                    "source_width":r.width, "source_height":r.height, "scale":scale,
                    "mime":"image/png", "grab_ms":0, "encode_ms":0, "layout_rev":rev
                })
            }
            Request::PointerButton { down, .. } => {
                self.held_button.store(*down, Ordering::Release);
                json!({})
            }
            Request::Guarded { layout_rev, action } => {
                let current = self.layout_rev.load(Ordering::Acquire);
                if !matches!(action.as_ref(), Request::PointerMove { .. }) {
                    anyhow::ensure!(
                        !self.held_button.load(Ordering::Acquire),
                        "input not idle: virtual keys or buttons still held"
                    );
                }
                anyhow::ensure!(
                    current != 0 && *layout_rev == current,
                    "display layout changed since observation, take another screenshot"
                );
                json!({})
            }
            _ => json!({}),
        };
        Ok(Reply { header: Header { ok: true, error: None, data, bytes: payload.len() as u64 }, payload })
    }
}

pub(super) fn params<T: serde::de::DeserializeOwned>(args: Value) -> Parameters<T> {
    Parameters(serde_json::from_value(args).unwrap())
}

pub(super) async fn focused(pen: bool) -> (CuaServer, Arc<Desktop>) {
    focused_rev(pen, 0, false).await
}

pub(super) async fn focused_rev(pen: bool, rev: u64, guarded: bool) -> (CuaServer, Arc<Desktop>) {
    let desktop = Arc::new(Desktop {
        pen,
        guarded,
        fail_frame: Default::default(),
        layout_rev: std::sync::atomic::AtomicU64::new(rev),
        held_button: Default::default(),
        calls: Mutex::default(),
    });
    let server = CuaServer::new(desktop.clone(), 80);
    server.switch_display(params(json!({"display":"HDMI-A-1", "max_side":80}))).await.unwrap();
    desktop.take();
    (server, desktop)
}

#[test]
fn every_pixel_partition_covers_its_source_once() {
    for source in 1..=128 {
        for image in 1..=source {
            let r = Rect { x: -103, y: 47, width: source, height: source };
            let view = View { source: r, image_size: (image, image), max_side: image, layout_rev: 0 };
            let mut edge = (r.x, r.y);
            for p in 0..image as i32 {
                let cell = view.crop([p, p, 1, 1]).unwrap();
                assert_eq!((cell.x, cell.y), edge);
                assert!(cell.width > 0 && cell.height > 0);
                edge = (cell.x + cell.width as i32, cell.y + cell.height as i32);
            }
            assert_eq!(edge, (r.x + source as i32, r.y + source as i32));
        }
    }
}

#[test]
fn change_detection_compares_geometry_and_rgb_only() {
    use image::{Rgba, RgbaImage};
    let a = RgbaImage::new(4, 2);
    let mut b = RgbaImage::from_pixel(4, 2, Rgba([16, 16, 16, 255]));
    assert_eq!(CuaServer::changed_ratio(&a, &b), 0.0);
    b.put_pixel(1, 1, Rgba([17, 16, 16, 0]));
    assert_eq!(CuaServer::changed_ratio(&a, &b), 0.125);
    assert_eq!(CuaServer::changed_ratio(&a, &RgbaImage::new(2, 4)), 1.0);
}

#[tokio::test]
async fn empty_private_desktop_hint_appends_only_on_explicit_private_screenshots_and_preserves_view() {
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let p = std::path::Path::new("/tmp").join(format!(
        "cua-hint-t-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut b = std::fs::DirBuilder::new();
    b.mode(0o700);
    b.create(&p).unwrap();
    struct Clean(std::path::PathBuf);
    impl Drop for Clean {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _clean = Clean(p.clone());
    let _sock = UnixListener::bind(p.join("control.sock")).unwrap();
    let dir_pin = Arc::new(std::fs::File::open(&p).unwrap());
    let sock_pin = kmscua_desktop::backend::open_cuad_socket_pin(&p.join("control.sock")).unwrap().0;

    struct HintMock {
        endpoint: Endpoint,
        win_count: AtomicI64, // -1 => None (error/unknown), >=0 => Some(n)
        probes: AtomicUsize,
    }
    impl Backend for HintMock {
        fn handedness(&self) -> Option<Handedness> {
            Some(Handedness::normal("mock private"))
        }
        fn requires_layout_guard(&self) -> bool {
            true
        }
        fn endpoint(&self) -> Endpoint {
            self.endpoint.clone()
        }
        fn window_count(&self) -> Option<u32> {
            self.probes.fetch_add(1, Ordering::AcqRel);
            let v = self.win_count.load(Ordering::Acquire);
            (v >= 0).then_some(v as u32)
        }
        fn call(&self, req: &Request) -> anyhow::Result<Reply> {
            let mut payload = Vec::new();
            let data = match req {
                Request::Screenshot { region, .. } => {
                    let r = region.unwrap_or(Rect { x: 0, y: 0, width: 320, height: 200 });
                    image::RgbaImage::new(r.width, r.height)
                        .write_to(&mut std::io::Cursor::new(&mut payload), image::ImageFormat::Png)?;
                    json!({
                        "origin_x":r.x, "origin_y":r.y, "width":r.width, "height":r.height,
                        "source_width":r.width, "source_height":r.height, "scale":1.0,
                        "mime":"image/png", "grab_ms":0, "encode_ms":0, "layout_rev":1
                    })
                }
                _ => json!({}),
            };
            Ok(Reply { header: Header { ok: true, error: None, data, bytes: payload.len() as u64 }, payload })
        }
    }

    // 1. Private endpoint with 0 windows -> image at [0], exact hint at [1], View preserved!
    let priv_mock = Arc::new(HintMock {
        endpoint: Endpoint::Private {
            dir: p.clone(),
            dir_pin: dir_pin.clone(),
            original_pin: sock_pin.clone(),
        },
        win_count: AtomicI64::new(0),
        probes: AtomicUsize::new(0),
    });
    let server = CuaServer::new(priv_mock.clone(), 320);
    let shot0 = server.screenshot(params(json!({}))).await.unwrap();
    assert_eq!(shot0.content.len(), 2);
    assert!(shot0.content[0].as_image().is_some());
    assert_eq!(
        shot0.content[1].as_text().unwrap().text,
        "No app windows on this private desktop yet. Start an app with private-desktop/control DIR run -- PROGRAM."
    );
    assert_eq!(priv_mock.probes.load(Ordering::Acquire), 1);

    // zoom, wait, wait_for_stable must NOT probe window_count!
    let zoom_res = server.zoom(params(json!({"region":[0,0,40,40]}))).await.unwrap();
    assert_eq!(zoom_res.content.len(), 1);
    let wait_res = server.wait(params(json!({"duration":0.0}))).await.unwrap();
    assert_eq!(wait_res.content.len(), 1);
    let stable_res = server.wait_for_stable(params(json!({"quiet_ms":10, "timeout_ms":30}))).await.unwrap();
    assert_eq!(stable_res.content.len(), 2); // text + image, no empty hint
    assert_eq!(priv_mock.probes.load(Ordering::Acquire), 1, "implicit frames/samples must not probe windows");

    // Failed/unknown window_count (None) returns [image] only AND keeps View alive for click!
    priv_mock.win_count.store(-1, Ordering::Release);
    let shot_unknown = server.screenshot(params(json!({}))).await.unwrap();
    assert_eq!(shot_unknown.content.len(), 1);
    assert!(server.view().is_ok());

    // Populated desktop (count = 1) returns [image] only; batch ordering preserves hint right after screenshot!
    priv_mock.win_count.store(0, Ordering::Release);
    let (stream, _other) = tokio::io::duplex(64);
    let service = rmcp::service::serve_directly(server.clone(), stream, None);
    let ctx =
        rmcp::service::RequestContext::new(rmcp::model::NumberOrString::Number(1), service.peer().clone());
    let req = rmcp::model::CallToolRequestParams::new("computer_batch".to_owned()).with_arguments(
        json!({"actions":[{"action":"screenshot"},{"action":"move","x":10,"y":10}]})
            .as_object()
            .unwrap()
            .clone(),
    );
    let batch0 = server.call_tool(req, ctx).await.unwrap();
    assert_eq!(batch0.content.len(), 2);
    assert!(batch0.content[0].as_image().is_some());
    assert!(batch0.content[1].as_text().unwrap().text.contains("No app windows"));

    priv_mock.win_count.store(1, Ordering::Release);
    let shot1 = server.screenshot(params(json!({}))).await.unwrap();
    assert_eq!(shot1.content.len(), 1);

    // 2. Non-private (Untracked / Cuad) endpoint NEVER schedules window_count!
    let non_priv = Arc::new(HintMock {
        endpoint: Endpoint::Untracked,
        win_count: AtomicI64::new(0),
        probes: AtomicUsize::new(0),
    });
    let non_priv_server = CuaServer::new(non_priv.clone(), 320);
    let np_shot = non_priv_server.screenshot(params(json!({}))).await.unwrap();
    assert_eq!(np_shot.content.len(), 1);
    assert_eq!(non_priv.probes.load(Ordering::Acquire), 0);

    // 3. Blocker #2: Dropping OR token-cancelling `call_tool("screenshot", max_side=160)` during
    // `window_count()` after a same-session scale change invalidates the undelivered new View!
    struct SlowWindowCount {
        endpoint: Endpoint,
        entered_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }
    impl Backend for SlowWindowCount {
        fn handedness(&self) -> Option<Handedness> {
            Some(Handedness::normal("mock private"))
        }
        fn requires_layout_guard(&self) -> bool {
            true
        }
        fn endpoint(&self) -> Endpoint {
            self.endpoint.clone()
        }
        fn window_count(&self) -> Option<u32> {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
                std::thread::sleep(Duration::from_millis(80));
            }
            Some(1)
        }
        fn call(&self, req: &Request) -> anyhow::Result<Reply> {
            let mut payload = Vec::new();
            let data = match req {
                Request::Screenshot { max_side, .. } => {
                    let side = max_side.unwrap_or(320);
                    let h = side * 200 / 320;
                    image::RgbaImage::new(side, h)
                        .write_to(&mut std::io::Cursor::new(&mut payload), image::ImageFormat::Png)?;
                    json!({
                        "origin_x":0, "origin_y":0, "width":side, "height":h,
                        "source_width":320, "source_height":200, "scale":320.0 / side as f64,
                        "mime":"image/png", "grab_ms":0, "encode_ms":0, "layout_rev":1
                    })
                }
                _ => json!({}),
            };
            Ok(Reply { header: Header { ok: true, error: None, data, bytes: payload.len() as u64 }, payload })
        }
    }

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let slow_mock = Arc::new(SlowWindowCount {
        endpoint: Endpoint::Private {
            dir: p.clone(),
            dir_pin: dir_pin.clone(),
            original_pin: sock_pin.clone(),
        },
        entered_tx: Mutex::new(Some(entered_tx)),
    });
    let slow_srv = CuaServer::new(slow_mock.clone(), 320);
    // Establish initial 320x200 View cleanly.
    let (s0, _o0) = tokio::io::duplex(64);
    let svc0 = rmcp::service::serve_directly(slow_srv.clone(), s0, None);
    let ctx0 =
        rmcp::service::RequestContext::new(rmcp::model::NumberOrString::Number(1), svc0.peer().clone());
    let req0 = rmcp::model::CallToolRequestParams::new("screenshot".to_owned())
        .with_arguments(json!({"max_side":320}).as_object().unwrap().clone());
    // Consume the initial oneshot after first screenshot? Re-install for the second screenshot!
    drop(entered_rx);
    slow_mock.entered_tx.lock().unwrap().take();
    slow_srv.call_tool(req0, ctx0).await.unwrap();
    assert_eq!(slow_srv.view().unwrap().image_size, (320, 200));

    // Drop a scale-changing `screenshot(max_side=160)` mid-`window_count()`: undelivered View must be invalidated!
    let (tx2, rx2) = tokio::sync::oneshot::channel();
    *slow_mock.entered_tx.lock().unwrap() = Some(tx2);
    let (s1, _o1) = tokio::io::duplex(64);
    let svc1 = rmcp::service::serve_directly(slow_srv.clone(), s1, None);
    let ctx1 =
        rmcp::service::RequestContext::new(rmcp::model::NumberOrString::Number(2), svc1.peer().clone());
    let req1 = rmcp::model::CallToolRequestParams::new("screenshot".to_owned())
        .with_arguments(json!({"max_side":160}).as_object().unwrap().clone());
    tokio::select! {
        _ = slow_srv.call_tool(req1, ctx1) => panic!("expected cancellation during window_count"),
        _ = rx2 => {}
    }
    assert!(slow_srv.view().is_err(), "dropped scale-changing screenshot must invalidate undelivered View");

    // Re-establish 320x200 View, then cancel via `ctx.ct.cancel()` mid-`window_count()`: must also invalidate!
    let (s2, _o2) = tokio::io::duplex(64);
    let svc2 = rmcp::service::serve_directly(slow_srv.clone(), s2, None);
    let ctx2 =
        rmcp::service::RequestContext::new(rmcp::model::NumberOrString::Number(3), svc2.peer().clone());
    let req2 = rmcp::model::CallToolRequestParams::new("screenshot".to_owned())
        .with_arguments(json!({"max_side":320}).as_object().unwrap().clone());
    slow_srv.call_tool(req2, ctx2).await.unwrap();
    assert_eq!(slow_srv.view().unwrap().image_size, (320, 200));

    let (tx3, rx3) = tokio::sync::oneshot::channel();
    *slow_mock.entered_tx.lock().unwrap() = Some(tx3);
    let (s3, _o3) = tokio::io::duplex(64);
    let svc3 = rmcp::service::serve_directly(slow_srv.clone(), s3, None);
    let ctx3 =
        rmcp::service::RequestContext::new(rmcp::model::NumberOrString::Number(4), svc3.peer().clone());
    let ct3 = ctx3.ct.clone();
    let req3 = rmcp::model::CallToolRequestParams::new("screenshot".to_owned())
        .with_arguments(json!({"max_side":160}).as_object().unwrap().clone());
    let srv3 = slow_srv.clone();
    let task3 = tokio::spawn(async move { srv3.call_tool(req3, ctx3).await });
    rx3.await.unwrap();
    ct3.cancel();
    assert!(task3.await.unwrap().is_err());
    assert!(
        slow_srv.view().is_err(),
        "ct-cancelled scale-changing screenshot must invalidate undelivered View"
    );
}
