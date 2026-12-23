use super::*;
use kmscua_proto::{Header, Reply};
use serde_json::{json, Value};

// An offset secondary display. Asking for an 80px screenshot halves both axes.
pub(super) const SIDE: Rect = Rect {
    x: 256,
    y: 24,
    width: 160,
    height: 96,
};

pub(super) struct Desktop {
    pen: bool,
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

    fn call(&self, req: &Request) -> anyhow::Result<Reply> {
        self.calls.lock().unwrap().push(req.clone());
        let mut payload = Vec::new();
        let data = match req {
            Request::Status => json!({
                "version": "test", "uptime_s": 0, "requests_served": 0,
                "pointer_device": "mouse", "keyboard_device": "keyboard",
                "pen_device": if self.pen { "stylus" } else { "" }, "cursor_supported": true,
                "desktop": {"x":0,"y":0,"width":416,"height":160},
                "displays": [{
                    "name":"HDMI-A-1", "crtc_id":1, "connector_id":2, "active":true,
                    "x":0, "y":0, "width":320, "height":192, "refresh_hz":60,
                    "desktop":SIDE, "scale":2.0
                }]
            }),
            Request::Screenshot {
                region, max_side, ..
            } => {
                let r = region.unwrap_or(Rect {
                    x: 0,
                    y: 0,
                    width: 416,
                    height: 160,
                });
                let scale = r.width.div_ceil(max_side.unwrap_or(r.width));
                let (w, h) = (r.width / scale, r.height / scale);
                image::RgbaImage::new(w, h).write_to(
                    &mut std::io::Cursor::new(&mut payload),
                    image::ImageFormat::Png,
                )?;
                json!({
                    "origin_x":r.x, "origin_y":r.y, "width":w, "height":h,
                    "source_width":r.width, "source_height":r.height, "scale":scale,
                    "mime":"image/png", "grab_ms":0, "encode_ms":0
                })
            }
            _ => json!({}),
        };
        Ok(Reply {
            header: Header {
                ok: true,
                error: None,
                data,
                bytes: payload.len() as u64,
            },
            payload,
        })
    }
}

fn params<T: serde::de::DeserializeOwned>(args: Value) -> Parameters<T> {
    Parameters(serde_json::from_value(args).unwrap())
}

pub(super) async fn focused(pen: bool, core_only: bool) -> (CuaServer, Arc<Desktop>) {
    let desktop = Arc::new(Desktop {
        pen,
        calls: Mutex::default(),
    });
    let server = CuaServer::new(desktop.clone(), 80, core_only);
    server
        .switch_display(params(json!({"display":"HDMI-A-1", "max_side":80})))
        .await
        .unwrap();
    desktop.take();
    (server, desktop)
}

#[tokio::test]
async fn direct_and_batched_strokes_share_view_and_style_after_zoom() {
    let (server, desktop) = focused(true, false).await;
    server
        .zoom(params(json!({"region":[10, 10, 25, 25]})))
        .await
        .unwrap();
    desktop.take();

    let mut args = json!({
        "points":[[1,2], [12,8,0.75], {"x":79, "y":47, "tilt_y":-34, "pressure":0}],
        "pressure":0.25, "tilt_x":-20, "tilt_y":10, "eraser":true,
        "duration":0.5, "smooth":true, "text":"ctrl+shift"
    });
    server.pen_stroke(params(args.clone())).await.unwrap();
    args["action"] = json!("pen_stroke");
    let result = server
        .computer_batch(params(json!({"actions":[args]})))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false));

    let expected = json!({
        "op":"pen_stroke", "eraser":true, "smooth":true, "duration":0.5,
        "modifiers":["ctrl+shift"],
        "points":[
            {"x":258, "y":28, "pressure":0.25, "tilt_x":-20, "tilt_y":10},
            {"x":280, "y":40, "pressure":0.75, "tilt_x":-20, "tilt_y":10},
            {"x":414, "y":118, "pressure":0.0, "tilt_x":-20, "tilt_y":-34}
        ]
    });
    assert_eq!(json!(desktop.take()), json!([expected, expected]));
}

#[tokio::test]
async fn invalid_stroke_stops_batch_before_any_input() {
    let (server, desktop) = focused(true, false).await;
    for points in [
        json!([]),
        json!([[2, 3], [80, 0]]),
        json!([[2, 3], [0, 48]]),
    ] {
        let result = server
            .computer_batch(params(json!({"actions":[
                {"action":"pen_stroke", "points":points},
                {"action":"pen_click", "coordinate":[1, 1]}
            ]})))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
        assert!(result.content[0]
            .as_text()
            .unwrap()
            .text
            .contains("pen_stroke failed"));
        assert!(result.content[1]
            .as_text()
            .unwrap()
            .text
            .contains(NOT_EXECUTED));
        assert!(desktop.take().is_empty());
    }
}

#[tokio::test]
async fn pen_routes_and_batch_schema_follow_capabilities() {
    for (pen, core) in [(true, false), (false, false), (true, true)] {
        let (server, desktop) = focused(pen, core).await;
        let routes = &server.tool_router.map;
        let enabled = pen && !core;
        for tool in ["pen_click", "pen_stroke"] {
            assert_eq!(routes.contains_key(tool), enabled);
        }
        let batch = &routes["computer_batch"].attr;
        let schema = serde_json::to_string(batch.input_schema.as_ref()).unwrap();
        for field in ["points", "smooth", "pressure", "eraser"] {
            assert_eq!(schema.contains(&format!("\"{field}\"")), enabled);
        }
        let result = server
            .computer_batch(params(json!({"actions":[
                {"action":"pen_click", "coordinate":[1, 1]}
            ]})))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(!enabled));
        assert_eq!(desktop.take().len(), usize::from(enabled));
    }
}

#[tokio::test]
async fn pen_settle_and_change_sample_only_the_selected_monitor() {
    let (server, desktop) = focused(true, false).await;
    let result = server
        .pen_click(params(json!({"coordinate":[5,6], "settle":true})))
        .await
        .unwrap();
    assert!(result.content.last().unwrap().as_image().is_some());
    let calls = desktop.take();
    assert!(matches!(calls[0], Request::PenClick { x: 266, y: 36, .. }));
    fn check_shots(shots: &[Request]) {
        assert!(shots.len() >= 3);
        for (i, req) in shots.iter().enumerate() {
            let Request::Screenshot { region, cursor, .. } = req else {
                panic!("{req:?}")
            };
            assert_eq!(*region, Some(SIDE));
            assert_eq!(*cursor, Some(i + 1 == shots.len()));
        }
    }
    check_shots(&calls[1..]);
    server
        .wait_for_change(params(json!({"timeout_ms":1})))
        .await
        .unwrap();
    check_shots(&desktop.take());
}
