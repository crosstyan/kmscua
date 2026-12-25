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
