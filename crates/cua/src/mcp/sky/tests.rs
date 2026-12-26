use super::*;
use crate::mcp::tests::{focused, focused_rev, params, SIDE};
use rmcp::{
    model::{CallToolRequestParams, NumberOrString},
    service::{serve_directly, RequestContext},
};
use serde_json::{json, Value};

async fn call(server: &CuaServer, name: &str, args: Value) -> Result<CallToolResult, ErrorData> {
    let (stream, _other) = tokio::io::duplex(64);
    let service = serve_directly(server.clone(), stream, None);
    let ctx = RequestContext::new(NumberOrString::Number(1), service.peer().clone());
    let request =
        CallToolRequestParams::new(name.to_owned()).with_arguments(args.as_object().unwrap().clone());
    server.call_tool(request, ctx).await
}

#[tokio::test]
async fn failed_switch_blocks_input_until_the_selected_display_is_captured() {
    let (server, desktop) = focused(true).await;
    desktop.fail_frame.store(true, std::sync::atomic::Ordering::Relaxed);
    call(&server, "switch_display", json!({"display":"all"})).await.unwrap_err();
    desktop.take();
    let point = json!({"x":1, "y":2});
    call(&server, "move", point.clone()).await.unwrap_err();
    assert!(desktop.take().is_empty());
    call(&server, "screenshot", json!({"max_side":416})).await.unwrap();
    call(&server, "move", point).await.unwrap();
    assert!(matches!(
        desktop.take().as_slice(),
        [Request::Screenshot { region: None, .. }, Request::PointerMove { x: 1, y: 2 }]
    ));
}

#[tokio::test]
async fn direct_and_batched_actions_match_in_screenshot_pixels() {
    let (server, desktop) = focused(true).await;
    let actions = json!([
        {"action":"move", "x":1, "y":2},
        {"action":"click", "x":5, "y":6, "mouse_button":"right", "click_count":2, "text":"shift"},
        {"action":"drag", "from_x":0, "from_y":0, "to_x":79, "to_y":47, "text":"ctrl"},
        {"action":"scroll", "x":6, "y":7, "scrollX":-3, "scrollY":5, "text":"alt"},
        {"action":"press_key", "key":"ctrl+s", "repeat":2},
        {"action":"type_text", "text":"水彩"},
        {"action":"pen_click", "x":4, "y":5, "pressure":0.75, "tilt_x":-5, "eraser":true, "text":"alt"},
        {"action":"pen_stroke", "points":[[0,0],[3,4,1]], "smooth":true, "duration":0.5, "text":"shift"}
    ]);
    for mut args in actions.as_array().unwrap().iter().cloned() {
        let name = args.as_object_mut().unwrap().remove("action").unwrap();
        let reply = call(&server, name.as_str().unwrap(), args).await.unwrap();
        assert_eq!(reply.is_error, Some(false), "{name}: {reply:?}");
    }
    let direct = json!(desktop.take());
    assert_eq!(
        direct,
        json!([
            {"op":"pointer_move", "x":258, "y":28},
            {"op":"click", "x":266, "y":36, "button":"right", "count":2, "modifiers":["shift"]},
            {"op":"drag", "from_x":256, "from_y":24, "to_x":414, "to_y":118, "steps":16,
             "button":"left", "modifiers":["ctrl"]},
            {"op":"scroll", "x":268, "y":38, "dx":-3, "dy":5, "modifiers":["alt"]},
            {"op":"key_combo", "keys":["ctrl+s"]},
            {"op":"key_combo", "keys":["ctrl+s"]},
            {"op":"type", "text":"水彩", "delay_ms":null},
            {"op":"pen_click", "x":264, "y":34, "pressure":0.75, "tilt_x":-5, "tilt_y":0,
             "eraser":true, "modifiers":["alt"]},
            {"op":"pen_stroke", "points":[
                {"x":256, "y":24, "pressure":0.5, "tilt_x":0, "tilt_y":0},
                {"x":262, "y":32, "pressure":1.0, "tilt_x":0, "tilt_y":0}
            ], "smooth":true, "duration":0.5, "eraser":false, "modifiers":["shift"]}
        ])
    );
    let result = call(&server, "computer_batch", json!({"actions":actions})).await.unwrap();
    assert_eq!(result.is_error, Some(false), "{result:?}");
    assert_eq!(result.content.len(), 1);
    assert_eq!(result.content[0].as_text().unwrap().text, "OK");
    assert_eq!(json!(desktop.take()), direct);
}

#[tokio::test]
async fn sky_schema_and_batch_agree_when_pen_is_unavailable() {
    for pen in [true, false] {
        let (server, desktop) = focused(pen).await;
        let tools = &server.tool_router;
        for old in ["left_click", "double_click", "mouse_move", "left_click_drag", "type", "key"] {
            assert!(!tools.has_route(old));
        }
        for (name, field) in [
            ("click", "click_count"),
            ("drag", "from_x"),
            ("move", "y"),
            ("scroll", "scrollX"),
            ("press_key", "key"),
            ("type_text", "text"),
        ] {
            assert!(tools.get(name).unwrap().input_schema["properties"].get(field).is_some());
        }
        let enabled = pen;
        let schema =
            serde_json::to_string(tools.get("computer_batch").unwrap().input_schema.as_ref()).unwrap();
        assert!(schema.contains("\"press_key\""));
        for name in ["pen_click", "pen_stroke"] {
            assert_eq!(tools.has_route(name), enabled);
            assert_eq!(schema.contains(&format!("\"{name}\"")), enabled);
        }
        if !enabled {
            assert!(call(&server, "pen_click", json!({"x":1, "y":1})).await.is_err());
            let result = call(
                &server,
                "computer_batch",
                json!({"actions":[
                    {"action":"pen_click", "x":1, "y":1},
                    {"action":"move", "x":1, "y":1}
                ]}),
            )
            .await
            .unwrap();
            assert_eq!(result.is_error, Some(true));
            assert!(desktop.take().is_empty());
        }
    }
}

#[tokio::test]
async fn unsupported_window_targets_are_rejected_before_dispatch() {
    let (server, desktop) = focused(true).await;
    for (tool, mut args) in [
        ("click", json!({"x":1,"y":2})),
        ("move", json!({"x":1,"y":2})),
        ("scroll", json!({"x":1,"y":2,"scrollY":1})),
        ("drag", json!({"from_x":1,"from_y":2,"to_x":3,"to_y":4})),
        ("press_key", json!({"key":"Return"})),
        ("type_text", json!({"text":"paste"})),
        ("pen_click", json!({"x":1,"y":2,"pressure":0.25})),
        ("pen_stroke", json!({"points":[[1,2],[3,4]]})),
        ("screenshot", json!({})),
        ("wait", json!({"duration":0})),
        ("zoom", json!({"region":[0,0,8,8]})),
    ] {
        args["app"] = json!("example");
        let direct = call(&server, tool, args.clone()).await.unwrap();
        assert_eq!(direct.is_error, Some(true), "{tool}");
        args["action"] = json!(tool);
        let batch = call(&server, "computer_batch", json!({"actions":[args]})).await.unwrap();
        assert_eq!(batch.is_error, Some(true), "{tool}");
    }
    assert!(desktop.take().is_empty());
}

#[tokio::test]
async fn invalid_coordinates_counts_and_ticks_never_reach_the_desktop() {
    let (server, desktop) = focused(true).await;
    let fresh = CuaServer::new(desktop.clone(), 80);
    let err = call(&fresh, "click", json!({"x":1, "y":1})).await.unwrap_err();
    assert!(err.message.contains("screenshot"));
    let err = call(&fresh, "wait_for_change", json!({"region":[0,0,2,2],"timeout_ms":1})).await.unwrap_err();
    assert!(err.message.contains("screenshot"));
    assert!(desktop.take().is_empty());

    for (tool, args) in [
        ("click", json!({"x":0, "y":0, "click_count":0})),
        ("click", json!({"x":0, "y":0, "click_count":4})),
        ("move", json!({"x":-1, "y":1})),
        ("drag", json!({"from_x":0, "from_y":0, "to_x":80, "to_y":1})),
        ("scroll", json!({"x":1, "y":2})),
        ("scroll", json!({"x":1, "y":2, "scrollX":-101})),
        ("scroll", json!({"x":1, "y":2, "scrollY":101})),
        ("press_key", json!({"key":"Return", "repeat":0})),
        ("press_key", json!({"key":"Return", "repeat":101})),
        ("zoom", json!({"region":[0,0,81,48]})),
        ("zoom", json!({"region":[i32::MIN,0,i32::MAX,48]})),
    ] {
        let err = call(&server, tool, args.clone()).await.expect_err(&format!("should reject {tool} {args}"));
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS, "{tool}");
    }
    assert!(desktop.take().is_empty());
}

#[tokio::test]
async fn batch_reports_failed_index_and_skips_later_actions() {
    let (server, desktop) = focused(false).await;
    let result = call(
        &server,
        "computer_batch",
        json!({"actions":[
            {"action":"click","x":1,"y":1},
            {"action":"scroll","x":2,"y":48,"scrollY":1},
            {"action":"press_key","key":"Return"}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(result.is_error, Some(true));
    let reason = &result.content.last().unwrap().as_text().unwrap().text;
    assert!(reason.contains("actions[1]") && reason.contains("outside"));
    assert!(matches!(desktop.take().as_slice(), [Request::Click { button: Button::Left, count: 1, .. }]));
}

#[tokio::test]
async fn batch_zoom_and_settle_preserve_the_new_screenshot_scale() {
    let (server, desktop) = focused(true).await;
    let result = call(
        &server,
        "computer_batch",
        json!({"actions":[
            {"action":"screenshot","max_side":40},
            {"action":"zoom","region":[35,15,40,24]},
            {"action":"click","x":39,"y":23,"settle":true},
            {"action":"move","x":39,"y":23},
            {"action":"wait","duration":0}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(result.is_error, Some(false), "{result:?}");
    assert_eq!(result.content.iter().filter(|c| c.as_image().is_some()).count(), 4);
    let calls = desktop.take();
    let Request::Screenshot { region, .. } = calls[1] else { panic!("expected a zoom") };
    assert_eq!(region, Some(Rect { x: 396, y: 84, width: 20, height: 36 }));
    assert!(matches!(calls[2], Request::Click { x: 412, y: 116, .. }));
    let n = calls.len();
    assert!(matches!(
        calls[n - 3],
        Request::Screenshot { region: Some(SIDE), cursor: Some(true), max_side: Some(40), .. }
    ));
    assert!(matches!(calls[n - 2], Request::PointerMove { x: 412, y: 116 }));
}

#[tokio::test]
async fn direct_and_batched_strokes_share_view_and_style_after_zoom() {
    let (server, desktop) = focused(true).await;
    server.zoom(params(json!({"region":[10, 10, 25, 25]}))).await.unwrap();
    desktop.take();

    let mut args = json!({
        "points":[[1,2], [12,8,0.75], {"x":79, "y":47, "tilt_y":-34, "pressure":0}],
        "pressure":0.25, "tilt_x":-20, "tilt_y":10, "eraser":true,
        "duration":0.5, "smooth":true, "text":"ctrl+shift"
    });
    server.pen_stroke(params(args.clone())).await.unwrap();
    args["action"] = json!("pen_stroke");
    let result = server.sky_batch(params(json!({"actions":[args]}))).await.unwrap();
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
    let (server, desktop) = focused(true).await;
    for points in [json!([]), json!([[2, 3], [80, 0]]), json!([[2, 3], [0, 48]])] {
        let result = server
            .sky_batch(params(json!({"actions":[
                {"action":"pen_stroke", "points":points},
                {"action":"pen_click", "x":1,"y":1}
            ]})))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
        assert!(result.content[0].as_text().unwrap().text.contains("actions[0] failed"));
        assert!(desktop.take().is_empty());
    }
}

#[tokio::test]
async fn pen_settle_and_change_sample_only_the_selected_monitor() {
    let (server, desktop) = focused(true).await;
    let result = server.sky_pen_click(params(json!({"x":5,"y":6, "settle":true}))).await.unwrap();
    assert!(result.content.last().unwrap().as_image().is_some());
    let calls = desktop.take();
    assert!(matches!(calls[0], Request::PenClick { x: 266, y: 36, .. }));
    fn check_shots(shots: &[Request]) {
        assert!(shots.len() >= 3);
        for (i, req) in shots.iter().enumerate() {
            let Request::Screenshot { region, cursor, .. } = req else { panic!("{req:?}") };
            assert_eq!(*region, Some(SIDE));
            assert_eq!(*cursor, Some(i + 1 == shots.len()));
        }
    }
    check_shots(&calls[1..]);
    server.wait_for_change(params(json!({"timeout_ms":1}))).await.unwrap();
    check_shots(&desktop.take());
}

#[tokio::test]
async fn mcp_wraps_all_gestures_with_layout_rev_supports_manual_drag_and_blocks_unguarded_kms() {
    use std::sync::atomic::Ordering;

    let (server, desktop) = focused_rev(true, 42, true).await;
    call(&server, "click", json!({"x":5, "y":6})).await.unwrap();
    call(&server, "move", json!({"x":1, "y":2})).await.unwrap();
    call(&server, "drag", json!({"from_x":0, "from_y":0, "to_x":10, "to_y":10})).await.unwrap();
    call(&server, "scroll", json!({"x":6, "y":7, "scrollY":2})).await.unwrap();
    call(&server, "press_key", json!({"key":"Return"})).await.unwrap();
    call(&server, "type_text", json!({"text":"hi"})).await.unwrap();
    call(&server, "hold_key", json!({"text":"shift", "duration":0.1})).await.unwrap();
    call(&server, "pen_click", json!({"x":4, "y":5})).await.unwrap();
    call(&server, "pen_stroke", json!({"points":[[0,0],[3,4]]})).await.unwrap();
    let batch = call(
        &server,
        "computer_batch",
        json!({"actions":[
            {"action":"click", "x":5, "y":6},
            {"action":"drag", "from_x":1, "from_y":1, "to_x":5, "to_y":5},
            {"action":"pen_stroke", "points":[[1,1],[2,2]]},
            {"action":"press_key", "key":"Return"}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(batch.is_error, Some(false), "{batch:?}");

    let calls = desktop.take();
    assert_eq!(calls.len(), 13);
    for req in &calls {
        assert!(matches!(req, Request::Guarded { layout_rev: 42, .. }), "expected guarded rev 42: {req:?}");
    }

    // Manual drag: left_mouse_down -> guarded move -> left_mouse_up must work on guarded KMS.
    call(&server, "left_mouse_down", json!({})).await.unwrap();
    call(&server, "move", json!({"x":12, "y":14})).await.unwrap();
    // Clicking while held is still rejected by is_idle.
    assert!(call(&server, "click", json!({"x":12, "y":14})).await.is_err());
    call(&server, "left_mouse_up", json!({})).await.unwrap();
    desktop.take();

    // Advance daemon layout_rev (simulating hotplug / layout update): stale actions must fail.
    desktop.layout_rev.store(43, Ordering::Release);
    let err = call(&server, "click", json!({"x":5, "y":6})).await.unwrap_err();
    assert!(err.message.contains("display layout changed"), "{}", err.message);

    // Zoom observing drifted layout_rev invalidates the stale View.
    let err = call(&server, "zoom", json!({"region":[0,0,10,10]})).await.unwrap_err();
    assert!(err.message.contains("display layout changed"), "{}", err.message);
    desktop.take();

    // Post-zoom invalidation on guarded KMS must reject press_key, type_text, hold_key and move
    // with ZERO writes reaching the backend.
    for (tool, args) in [
        ("move", json!({"x":1, "y":2})),
        ("press_key", json!({"key":"Return"})),
        ("type_text", json!({"text":"blocked"})),
        ("hold_key", json!({"text":"a", "duration":0.1})),
    ] {
        let err = call(&server, tool, args).await.unwrap_err();
        assert!(err.message.contains("screenshot"), "{tool}: {}", err.message);
    }
    assert!(desktop.take().is_empty(), "post-zoom invalidated view must emit zero backend calls");

    // Fresh screenshot refreshes View.layout_rev to 43 and unblocks gestures.
    call(&server, "screenshot", json!({})).await.unwrap();
    call(&server, "click", json!({"x":5, "y":6})).await.unwrap();
    let calls = desktop.take();
    assert!(matches!(calls.last(), Some(Request::Guarded { layout_rev: 43, .. })), "{calls:?}");

    // layout_rev == 0 on guarded KMS must fail both zoom and screenshot without leaving a valid View.
    desktop.layout_rev.store(0, Ordering::Release);
    let err = call(&server, "zoom", json!({"region":[0,0,10,10]})).await.unwrap_err();
    assert!(err.message.contains("layout_rev=0") || err.message.contains("layout"), "{}", err.message);
    let err = call(&server, "screenshot", json!({})).await.unwrap_err();
    assert!(err.message.contains("layout_rev=0"), "{}", err.message);
    desktop.take();
    assert!(call(&server, "press_key", json!({"key":"Return"})).await.is_err());
    assert!(desktop.take().is_empty());
}

#[tokio::test]
async fn batch_stops_if_layout_rev_drifts_after_intermediate_screenshot() {
    use std::sync::atomic::{AtomicU64, Ordering};

    struct DriftOnSecondShot {
        rev: AtomicU64,
        shots: AtomicU64,
        calls: Mutex<Vec<Request>>,
    }
    impl Backend for DriftOnSecondShot {
        fn handedness(&self) -> Option<Handedness> {
            Some(Handedness::normal("mock"))
        }
        fn requires_layout_guard(&self) -> bool {
            true
        }
        fn call(&self, req: &Request) -> anyhow::Result<kmscua::Reply> {
            self.calls.lock().unwrap().push(req.clone());
            let mut payload = Vec::new();
            let data = match req {
                Request::Screenshot { .. } => {
                    let n = self.shots.fetch_add(1, Ordering::AcqRel);
                    let rev = if n >= 1 {
                        self.rev.store(43, Ordering::Release);
                        43
                    } else {
                        self.rev.load(Ordering::Acquire)
                    };
                    image::RgbaImage::new(40, 20)
                        .write_to(&mut std::io::Cursor::new(&mut payload), image::ImageFormat::Png)?;
                    json!({
                        "origin_x":0, "origin_y":0, "width":40, "height":20,
                        "source_width":400, "source_height":200, "scale":10.0,
                        "mime":"image/png", "grab_ms":0, "encode_ms":0, "layout_rev":rev
                    })
                }
                Request::Guarded { layout_rev, .. } => {
                    let cur = self.rev.load(Ordering::Acquire);
                    anyhow::ensure!(*layout_rev == cur, "stale");
                    json!({})
                }
                _ => json!({}),
            };
            Ok(kmscua::Reply {
                header: kmscua::Header { ok: true, error: None, data, bytes: payload.len() as u64 },
                payload,
            })
        }
    }

    let backend = Arc::new(DriftOnSecondShot {
        rev: AtomicU64::new(42),
        shots: AtomicU64::new(0),
        calls: Mutex::default(),
    });
    let server = CuaServer::new(backend.clone(), 80);
    call(&server, "screenshot", json!({})).await.unwrap();
    backend.calls.lock().unwrap().clear();

    // Batch runs an intermediate screenshot (which observes drift 42 -> 43) followed by a pre-planned click.
    // The batch MUST stop before executing the pre-planned click against the unseen rev 43!
    let result = call(
        &server,
        "computer_batch",
        json!({"actions":[
            {"action":"screenshot"},
            {"action":"click", "x":10, "y":10}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let text = result.content.last().unwrap().as_text().unwrap().text.as_str();
    assert!(text.contains("actions[1]") && text.contains("layout changed during batch"), "{text}");
    assert!(
        !backend.calls.lock().unwrap().iter().any(|r| matches!(r, Request::Guarded { .. })),
        "pre-planned click must not execute after layout drift"
    );
}

#[tokio::test]
async fn switch_display_primary_uses_explicit_primary_flag_and_rejects_mid_switch_swap() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct DualMonitor {
        swap_mid_switch: AtomicBool,
        zero_status_rev: AtomicBool,
        shots: std::sync::atomic::AtomicUsize,
    }
    impl Backend for DualMonitor {
        fn handedness(&self) -> Option<Handedness> {
            Some(Handedness::normal("mock"))
        }
        fn requires_layout_guard(&self) -> bool {
            true
        }
        fn call(&self, req: &Request) -> anyhow::Result<kmscua::Reply> {
            let mut payload = Vec::new();
            let data = match req {
                Request::Status => {
                    let rev = if self.zero_status_rev.load(Ordering::Acquire) { 0 } else { 5 };
                    json!({
                        "layout_rev": rev, "seat": "seat0", "version": "test",
                        "uptime_s": 0, "requests_served": 0,
                        "pointer_device": "mouse", "keyboard_device": "keyboard",
                        "pen_device": "", "cursor_supported": true,
                        "desktop": {"x":0,"y":0,"width":3840,"height":1080},
                        "displays": [
                            {"name":"DP-1","crtc_id":1,"connector_id":1,"active":true,"primary":false,
                             "x":0,"y":0,"width":1920,"height":1080,"refresh_hz":60,
                             "desktop":{"x":0,"y":0,"width":1920,"height":1080},"scale":1.0},
                            {"name":"DP-2","crtc_id":2,"connector_id":2,"active":true,"primary":true,
                             "x":1920,"y":0,"width":1920,"height":1080,"refresh_hz":60,
                             "desktop":{"x":1920,"y":0,"width":1920,"height":1080},"scale":1.0}
                        ]
                    })
                }
                Request::Screenshot { region, .. } => {
                    self.shots.fetch_add(1, Ordering::AcqRel);
                    let r = region.unwrap();
                    let shot_rev = if self.swap_mid_switch.load(Ordering::Acquire) { 6 } else { 5 };
                    image::RgbaImage::new(16, 9)
                        .write_to(&mut std::io::Cursor::new(&mut payload), image::ImageFormat::Png)?;
                    json!({
                        "origin_x":r.x, "origin_y":r.y, "width":16, "height":9,
                        "source_width":r.width, "source_height":r.height, "scale":120.0,
                        "mime":"image/png", "grab_ms":0, "encode_ms":0, "layout_rev":shot_rev
                    })
                }
                _ => json!({}),
            };
            Ok(kmscua::Reply {
                header: kmscua::Header { ok: true, error: None, data, bytes: payload.len() as u64 },
                payload,
            })
        }
    }

    let backend = Arc::new(DualMonitor {
        swap_mid_switch: AtomicBool::new(false),
        zero_status_rev: AtomicBool::new(false),
        shots: Default::default(),
    });
    let server = CuaServer::new(backend.clone(), 80);
    call(&server, "switch_display", json!({"display":"primary"})).await.unwrap();
    let v = server.view().unwrap();
    assert_eq!(v.source, Rect { x: 1920, y: 0, width: 1920, height: 1080 });
    assert_eq!(v.layout_rev, 5);

    // Zero Status.layout_rev on guarded Primary/Connector selection must reject BEFORE capture!
    backend.zero_status_rev.store(true, Ordering::Release);
    let shots_before = backend.shots.load(Ordering::Acquire);
    let err = call(&server, "switch_display", json!({"display":"primary"})).await.unwrap_err();
    assert!(err.message.contains("layout_rev=0"), "{}", err.message);
    assert_eq!(backend.shots.load(Ordering::Acquire), shots_before);
    assert!(server.view().is_err());

    // Layout changes between Status (rev 5) and Screenshot (rev 6): switch_display must reject
    // and leave View unavailable instead of publishing a stale crop.
    backend.zero_status_rev.store(false, Ordering::Release);
    backend.swap_mid_switch.store(true, Ordering::Release);
    let err = call(&server, "switch_display", json!({"display":"DP-1"})).await.unwrap_err();
    assert!(err.message.contains("display layout changed"), "{}", err.message);
    assert!(server.view().is_err());
}

#[tokio::test]
async fn non_seat0_mcp_fails_closed_when_unreachable_and_revalidates_across_daemon_swap() {
    use std::sync::atomic::{AtomicU8, Ordering};

    // Mode 0 = unreachable, 1 = seat0, 2 = seat-kmscua (virtual).
    struct SwappingDaemon {
        mode: AtomicU8,
    }
    impl Backend for SwappingDaemon {
        fn call(&self, req: &Request) -> anyhow::Result<kmscua::Reply> {
            match req {
                Request::Status => match self.mode.load(Ordering::Acquire) {
                    0 => anyhow::bail!("connection refused"),
                    1 => Ok(kmscua::Reply::ok(
                        json!({
                            "layout_rev": 1, "seat": "seat0", "version": "test",
                            "uptime_s": 0, "requests_served": 0,
                            "gpu_driver": "nvidia-drm",
                            "pointer_device": "kmscua absolute pointer",
                            "keyboard_device": "kmscua keyboard",
                            "pen_device": "", "cursor_supported": true,
                            "desktop": {"x":0,"y":0,"width":2560,"height":1440},
                            "displays": []
                        }),
                        vec![],
                    )),
                    _ => Ok(kmscua::Reply::ok(
                        json!({
                            "layout_rev": 3, "seat": "seat-kmscua", "version": "test",
                            "uptime_s": 0, "requests_served": 0,
                            "gpu_driver": "vkms",
                            "pointer_device": "kmscua@seat-kmscua absolute pointer",
                            "keyboard_device": "kmscua@seat-kmscua keyboard",
                            "pen_device": "", "cursor_supported": true,
                            "desktop": {"x":0,"y":0,"width":1920,"height":1080},
                            "displays": []
                        }),
                        vec![],
                    )),
                },
                _ => anyhow::bail!("unexpected {req:?}"),
            }
        }
    }

    let backend = Arc::new(SwappingDaemon { mode: AtomicU8::new(0) });
    // Unreachable daemon fails closed (ambient D-Bus disabled; SWAYSOCK tested explicitly via from_status_with_sway).
    let no_sway = SessionPolicy::from_status_with_sway(None, false);
    assert!(no_sway.is_unknown() && !no_sway.allow_ambient_dbus && !no_sway.can_auto_layout());
    let with_sway = SessionPolicy::from_status_with_sway(None, true);
    assert!(with_sway.is_unknown() && !with_sway.allow_ambient_dbus && with_sway.can_auto_layout());

    let initial_policy = SessionPolicy::resolve(&*backend);
    assert!(initial_policy.is_unknown());
    assert!(!initial_policy.allow_ambient_dbus);

    let server = CuaServer::new_with_policy(backend.clone(), no_sway.clone(), 80);
    assert!(no_sway.focused_without_atspi(&*backend).expect("unknown seat must fail closed").is_err());
    if std::env::var_os("SWAYSOCK").is_none() {
        assert!(call(&server, "get_focused", json!({})).await.is_err());
    }

    // First daemon comes up as seat0, then gets replaced at the same socket path by seat-kmscua.
    backend.mode.store(1, Ordering::Release);
    let _ = server.resolved_policy().await;
    assert_eq!(server.policy.lock().unwrap().seat(), Some("seat0"));
    *server.hand.lock().await =
        Some((std::time::Instant::now(), Handedness { swapped: true, source: "cached seat0".into() }));

    // Swap to seat-kmscua: CuaServer must revalidate immediately instead of keeping cached Seat0!
    backend.mode.store(2, Ordering::Release);
    let swapped_policy = server.resolved_policy().await;
    assert_eq!(swapped_policy.seat(), Some("seat-kmscua"));
    assert!(!swapped_policy.allow_ambient_dbus);
    assert_eq!(server.policy.lock().unwrap().seat(), Some("seat-kmscua"));
    assert!(server.hand.lock().await.is_none(), "cached handedness must clear on seat change");

    let status: kmscua::Status = backend.call(&Request::Status).unwrap().data().unwrap();
    let isolated_no_sway = SessionPolicy::from_status_with_sway(Some(&status), false);
    let isolated_err = isolated_no_sway
        .focused_without_atspi(&*backend)
        .expect("isolated seat must not fall back to AT-SPI")
        .unwrap_err()
        .to_string();
    assert!(isolated_err.contains("seat-kmscua"), "{isolated_err}");

    if std::env::var_os("SWAYSOCK").is_none() {
        let focus_err = call(&server, "get_focused", json!({})).await.unwrap_err();
        assert!(focus_err.message.contains("seat-kmscua"), "{}", focus_err.message);
        if std::env::var_os("KMSCUA_BUTTONS").is_none() {
            let doc = call(&server, "doctor", json!({})).await.unwrap();
            let text = doc.content[0].as_text().unwrap().text.as_str();
            let val: Value = serde_json::from_str(text).unwrap();
            assert_eq!(val["buttons"]["swapped"], false);
            assert!(val["buttons"]["source"].as_str().unwrap().contains("non-seat0 daemon"));
        }
    }
}

#[tokio::test]
async fn left_mouse_up_releases_the_exact_physical_button_pressed_by_left_mouse_down() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FlippingHand {
        swapped: AtomicBool,
        calls: Mutex<Vec<Request>>,
    }
    impl Backend for FlippingHand {
        fn handedness(&self) -> Option<Handedness> {
            Some(Handedness { swapped: self.swapped.load(Ordering::Acquire), source: "test".into() })
        }
        fn call(&self, req: &Request) -> anyhow::Result<kmscua::Reply> {
            self.calls.lock().unwrap().push(req.clone());
            Ok(kmscua::Reply::ok(json!({}), vec![]))
        }
    }

    let backend = Arc::new(FlippingHand { swapped: AtomicBool::new(true), calls: Mutex::default() });
    let server = CuaServer::new(backend.clone(), 80);
    // Swapped handedness: left_mouse_down sends physical Right down.
    call(&server, "left_mouse_down", json!({})).await.unwrap();
    // Flip handedness mid-hold and expire cache: left_mouse_up MUST still release physical Right!
    backend.swapped.store(false, Ordering::Release);
    *server.hand.lock().await = None;
    call(&server, "left_mouse_up", json!({})).await.unwrap();

    let calls = backend.calls.lock().unwrap();
    assert!(
        matches!(
            calls.as_slice(),
            [
                Request::PointerButton { button: Button::Right, down: true },
                Request::PointerButton { button: Button::Right, down: false },
            ]
        ),
        "{calls:?}"
    );
}

#[tokio::test]
async fn second_left_mouse_down_is_rejected_across_handedness_flip() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FlippingHand {
        swapped: AtomicBool,
        calls: Mutex<Vec<Request>>,
    }
    impl Backend for FlippingHand {
        fn handedness(&self) -> Option<Handedness> {
            Some(Handedness { swapped: self.swapped.load(Ordering::Acquire), source: "test".into() })
        }
        fn call(&self, req: &Request) -> anyhow::Result<kmscua::Reply> {
            self.calls.lock().unwrap().push(req.clone());
            Ok(kmscua::Reply::ok(json!({}), vec![]))
        }
    }

    let backend = Arc::new(FlippingHand { swapped: AtomicBool::new(true), calls: Mutex::default() });
    let server = CuaServer::new(backend.clone(), 80);
    call(&server, "left_mouse_down", json!({})).await.unwrap();
    backend.swapped.store(false, Ordering::Release);
    *server.hand.lock().await = None;

    // A second down while held must fail before resolving/emitting a conflicting physical button.
    let err = call(&server, "left_mouse_down", json!({})).await.unwrap_err();
    assert!(err.message.contains("already held"), "{}", err.message);

    // Subsequent up still releases the original physical Right button.
    call(&server, "left_mouse_up", json!({})).await.unwrap();
    let calls = backend.calls.lock().unwrap();
    assert!(
        matches!(
            calls.as_slice(),
            [
                Request::PointerButton { button: Button::Right, down: true },
                Request::PointerButton { button: Button::Right, down: false },
            ]
        ),
        "{calls:?}"
    );
}

#[tokio::test]
async fn physical_revalidation_does_not_deadlock_when_seat_flips_or_fails() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct FlappingSeat {
        status_calls: AtomicUsize,
        buttons: Mutex<Vec<(Button, bool)>>,
    }
    impl Backend for FlappingSeat {
        fn call(&self, req: &Request) -> anyhow::Result<kmscua::Reply> {
            match req {
                Request::Status => {
                    let n = self.status_calls.fetch_add(1, Ordering::AcqRel);
                    match n {
                        0 => Ok(kmscua::Reply::ok(
                            json!({
                                "layout_rev": 1, "seat": "seat-kmscua", "version": "test",
                                "uptime_s": 0, "requests_served": 0, "gpu_driver": "vkms",
                                "pointer_device": "kmscua@seat-kmscua absolute pointer",
                                "keyboard_device": "kmscua@seat-kmscua keyboard",
                                "pen_device": "", "cursor_supported": true,
                                "desktop": {"x":0,"y":0,"width":1920,"height":1080},
                                "displays": []
                            }),
                            vec![],
                        )),
                        1 => Ok(kmscua::Reply::ok(
                            json!({
                                "layout_rev": 2, "seat": "seat0", "version": "test",
                                "uptime_s": 0, "requests_served": 0, "gpu_driver": "nvidia-drm",
                                "pointer_device": "kmscua absolute pointer",
                                "keyboard_device": "kmscua keyboard",
                                "pen_device": "", "cursor_supported": true,
                                "desktop": {"x":0,"y":0,"width":2560,"height":1440},
                                "displays": []
                            }),
                            vec![],
                        )),
                        _ => anyhow::bail!("daemon temporarily unreachable"),
                    }
                }
                Request::PointerButton { button, down } => {
                    self.buttons.lock().unwrap().push((*button, *down));
                    Ok(kmscua::Reply::ok(json!({}), vec![]))
                }
                _ => anyhow::bail!("unexpected {req:?}"),
            }
        }
    }

    let backend = Arc::new(FlappingSeat { status_calls: AtomicUsize::new(0), buttons: Mutex::default() });
    let initial = SessionPolicy::resolve(&*backend); // consumes status #0 -> seat-kmscua
    assert_eq!(initial.seat(), Some("seat-kmscua"));
    let server = CuaServer::new_with_policy(backend.clone(), initial, 80);

    // Status #1 returns seat0 (seat changed from seat-kmscua on cache miss): must NOT deadlock,
    // and must resolve policy ONCE per physical lookup (total status calls = 2).
    tokio::time::timeout(Duration::from_secs(2), call(&server, "left_mouse_down", json!({})))
        .await
        .expect("left_mouse_down deadlocked on seat flip")
        .unwrap();
    assert_eq!(backend.status_calls.load(Ordering::Acquire), 2);

    // Status #2 fails transiently (seat0 -> Unknown): follow-up tools must NOT deadlock!
    tokio::time::timeout(Duration::from_secs(2), call(&server, "left_mouse_up", json!({})))
        .await
        .expect("left_mouse_up deadlocked after seat flip")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), call(&server, "doctor", json!({})))
        .await
        .expect("doctor deadlocked on transient status error")
        .unwrap();

    let buttons = backend.buttons.lock().unwrap();
    assert_eq!(buttons.len(), 2, "{buttons:?}");
    assert!(buttons[0].1 && !buttons[1].1 && buttons[0].0 == buttons[1].0, "{buttons:?}");
}

#[tokio::test]
async fn left_mouse_down_interrupted_by_shutdown_and_dropped_reply_always_releases() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    // Case A: delayed `down` interrupted mid-flight (like SIGTERM during serve()):
    // `shutdown_cleanup` must serialize behind the dispatched `down` and send matching `up`.
    struct DelayedDown {
        entered_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        calls: Mutex<Vec<Request>>,
    }
    impl Backend for DelayedDown {
        fn handedness(&self) -> Option<Handedness> {
            Some(Handedness { swapped: true, source: "test".into() })
        }
        fn call(&self, req: &Request) -> anyhow::Result<kmscua::Reply> {
            self.calls.lock().unwrap().push(req.clone());
            if matches!(req, Request::PointerButton { down: true, .. }) {
                if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                std::thread::sleep(Duration::from_millis(120));
            }
            Ok(kmscua::Reply::ok(json!({}), vec![]))
        }
    }

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let delayed = Arc::new(DelayedDown { entered_tx: Mutex::new(Some(entered_tx)), calls: Mutex::default() });
    let server_a = CuaServer::new(delayed.clone(), 80);
    tokio::select! {
        _ = call(&server_a, "left_mouse_down", json!({})) => panic!("expected cancellation before reply"),
        _ = entered_rx => {}
    }
    server_a.shutdown_cleanup().await.unwrap();
    {
        let calls = delayed.calls.lock().unwrap();
        assert!(
            matches!(
                calls.as_slice(),
                [
                    Request::PointerButton { button: Button::Right, down: true },
                    Request::PointerButton { button: Button::Right, down: false },
                ]
            ),
            "{calls:?}"
        );
    }

    // Case B: `down` drops reply AND compensating `up` fails once; record is retained so
    // shutdown_cleanup reports failure while failing, then succeeds once backend recovers.
    struct FlakyRelease {
        fail_down: AtomicBool,
        fail_up: AtomicBool,
        calls: Mutex<Vec<Request>>,
    }
    impl Backend for FlakyRelease {
        fn handedness(&self) -> Option<Handedness> {
            Some(Handedness { swapped: true, source: "test".into() })
        }
        fn call(&self, req: &Request) -> anyhow::Result<kmscua::Reply> {
            self.calls.lock().unwrap().push(req.clone());
            match req {
                Request::PointerButton { down: true, .. } if self.fail_down.load(Ordering::Acquire) => {
                    anyhow::bail!("dropped reply after press")
                }
                Request::PointerButton { down: false, .. } if self.fail_up.load(Ordering::Acquire) => {
                    anyhow::bail!("release transport failed")
                }
                _ => Ok(kmscua::Reply::ok(json!({}), vec![])),
            }
        }
    }

    let flaky = Arc::new(FlakyRelease {
        fail_down: AtomicBool::new(true),
        fail_up: AtomicBool::new(true),
        calls: Mutex::default(),
    });
    let server_b = CuaServer::new(flaky.clone(), 80);
    let err = call(&server_b, "left_mouse_down", json!({})).await.unwrap_err();
    assert!(err.message.contains("compensating release failed"), "{}", err.message);
    // Cleanup while release still fails MUST report error and keep the button recorded.
    assert!(server_b.shutdown_cleanup().await.is_err());
    // Once backend recovers, cleanup succeeds and releases physical Right.
    flaky.fail_up.store(false, Ordering::Release);
    server_b.shutdown_cleanup().await.unwrap();
    {
        let calls = flaky.calls.lock().unwrap();
        assert!(
            matches!(
                calls.as_slice(),
                [
                    Request::PointerButton { button: Button::Right, down: true },
                    Request::PointerButton { button: Button::Right, down: false },
                    Request::PointerButton { button: Button::Right, down: false },
                    Request::PointerButton { button: Button::Right, down: false },
                ]
            ),
            "{calls:?}"
        );
    }

    // Case C: `down` drops reply and immediate compensating `up` succeeds -> shutdown sends no extra `up`.
    let flaky_ok = Arc::new(FlakyRelease {
        fail_down: AtomicBool::new(true),
        fail_up: AtomicBool::new(false),
        calls: Mutex::default(),
    });
    let server_c = CuaServer::new(flaky_ok.clone(), 80);
    assert!(call(&server_c, "left_mouse_down", json!({})).await.is_err());
    server_c.shutdown_cleanup().await.unwrap();
    let calls = flaky_ok.calls.lock().unwrap();
    assert!(
        matches!(
            calls.as_slice(),
            [
                Request::PointerButton { button: Button::Right, down: true },
                Request::PointerButton { button: Button::Right, down: false },
            ]
        ),
        "{calls:?}"
    );
}

#[tokio::test]
async fn cuad_and_private_socket_pins_emit_one_shot_notice_and_block_cross_generation_input() {
    use kmscua::{read_json_frame, write_frame, Client, Header};
    use kmscua_desktop::private_desktop::PrivateDesktop;
    use std::io::{Read, Write};
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    struct TempDir0700(std::path::PathBuf);
    impl TempDir0700 {
        fn new() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let base = std::path::Path::new("/tmp");
            for _ in 0..256 {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let p = base.join(format!("cua-t-{}-{n}", std::process::id()));
                let mut b = std::fs::DirBuilder::new();
                b.mode(0o700);
                if b.create(&p).is_ok() {
                    return Self(p);
                }
            }
            panic!("could not allocate 0700 test directory");
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempDir0700 {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct KeyGate {
        received: Arc<tokio::sync::Notify>,
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }

    impl KeyGate {
        fn release(&self) {
            let (lock, cv) = &*self.gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
    }

    struct MockCuad {
        stop: Arc<AtomicBool>,
        calls: Arc<Mutex<Vec<Request>>>,
        next_screenshot_delay_ms: Arc<std::sync::atomic::AtomicU64>,
        next_key_gate: Arc<Mutex<Option<KeyGate>>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockCuad {
        fn bind(path: &std::path::Path, seat: &'static str, rev: u64) -> Self {
            Self::bind_with_hook(path, seat, rev, None)
        }

        fn delay_next_screenshot_ms(&self, ms: u64) {
            self.next_screenshot_delay_ms.store(ms, Ordering::Release);
        }

        fn hold_next_key(&self) -> KeyGate {
            let g = KeyGate {
                received: Arc::new(tokio::sync::Notify::new()),
                gate: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
            };
            *self.next_key_gate.lock().unwrap() =
                Some(KeyGate { received: g.received.clone(), gate: g.gate.clone() });
            g
        }

        fn bind_with_hook(
            path: &std::path::Path,
            seat: &'static str,
            rev: u64,
            swap_after_first_click: Option<(std::path::PathBuf, Arc<Mutex<Option<MockCuad>>>)>,
        ) -> Self {
            let _ = std::fs::remove_file(path);
            let listener = UnixListener::bind(path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let calls = Arc::new(Mutex::new(Vec::new()));
            let next_screenshot_delay_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let next_key_gate: Arc<Mutex<Option<KeyGate>>> = Arc::new(Mutex::new(None));
            let stop_bg = stop.clone();
            let calls_bg = calls.clone();
            let delay_bg = next_screenshot_delay_ms.clone();
            let key_gate_bg = next_key_gate.clone();
            let handle = std::thread::spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    let mut stream = match listener.accept() {
                        Ok((s, _)) => s,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                            continue;
                        }
                        Err(_) => break,
                    };
                    stream.set_nonblocking(false).unwrap();
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(raw) = read_json_frame(&mut stream) else { continue };
                    let req: Request = serde_json::from_slice(&raw).unwrap();
                    calls_bg.lock().unwrap().push(req.clone());
                    let inner = match &req {
                        Request::Guarded { action, .. } => action.as_ref(),
                        other => other,
                    };
                    let mut payload = Vec::new();
                    let data = match inner {
                        Request::Status => json!({
                            "layout_rev": rev,
                            "seat": seat,
                            "version": "test",
                            "build_id": "same-build",
                            "build": "test (same-build)",
                            "uptime_s": 0,
                            "requests_served": 0,
                            "pointer_device": if seat == "seat0" { "kmscua absolute pointer" } else { "kmscua@seat-kmscua absolute pointer" },
                            "keyboard_device": "keyboard",
                            "pen_device": "stylus",
                            "cursor_supported": true,
                            "desktop": {"x":0,"y":0,"width":416,"height":160},
                            "displays": [{
                                "name":"HDMI-A-1", "crtc_id":1, "connector_id":2, "active":true, "primary":true,
                                "x":0, "y":0, "width":320, "height":192, "refresh_hz":60,
                                "desktop":SIDE, "scale":2.0
                            }]
                        }),
                        Request::Screenshot { region, max_side, .. } => {
                            let d = delay_bg.swap(0, Ordering::AcqRel);
                            if d > 0 {
                                std::thread::sleep(std::time::Duration::from_millis(d));
                            }
                            let r = region.unwrap_or(Rect { x: 0, y: 0, width: 416, height: 160 });
                            let scale = r.width.div_ceil(max_side.unwrap_or(r.width));
                            let (w, h) = (r.width / scale, r.height / scale);
                            image::RgbaImage::new(w, h)
                                .write_to(&mut std::io::Cursor::new(&mut payload), image::ImageFormat::Png)
                                .unwrap();
                            json!({
                                "origin_x":r.x, "origin_y":r.y, "width":w, "height":h,
                                "source_width":r.width, "source_height":r.height, "scale":scale,
                                "mime":"image/png", "grab_ms":0, "encode_ms":0, "layout_rev":rev
                            })
                        }
                        Request::KeyCombo { .. } => {
                            if let Some(kg) = key_gate_bg.lock().unwrap().take() {
                                kg.received.notify_one();
                                let (lock, cv) = &*kg.gate;
                                let mut done = lock.lock().unwrap();
                                while !*done {
                                    let (next, res) =
                                        cv.wait_timeout(done, std::time::Duration::from_secs(2)).unwrap();
                                    done = next;
                                    if res.timed_out() {
                                        break;
                                    }
                                }
                            }
                            json!({})
                        }
                        _ => json!({}),
                    };
                    // Complete socket rebind BEFORE replying to actions[0] so actions[1] never races!
                    if matches!(inner, Request::Click { .. }) {
                        if let Some((ref sock_p, ref slot)) = swap_after_first_click {
                            let mut g = slot.lock().unwrap();
                            if g.is_none() {
                                *g = Some(MockCuad::bind(sock_p, seat, rev));
                            }
                        }
                    }
                    let header = Header { ok: true, error: None, data, bytes: payload.len() as u64 };
                    let _ = write_frame(&mut stream, &serde_json::to_vec(&header).unwrap(), &payload);
                }
            });
            Self { stop, calls, next_screenshot_delay_ms, next_key_gate, handle: Some(handle) }
        }

        fn take(&self) -> Vec<Request> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    impl Drop for MockCuad {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                h.join().unwrap();
            }
        }
    }

    // 1. Start CuaServer BEFORE cuad socket exists: doctor works while down, ALL other tools
    // (including wait_for_stable, get_focused, cursor_position, left_mouse_down) fail closed via
    // blocking(), and first live screenshot after daemon starts is silent!
    let dir = TempDir0700::new();
    let sock = dir.path().join("cuad.sock");
    let client = Arc::new(Client::new(&sock));
    let policy = SessionPolicy::from_status_with_sway(None, false);
    let server = CuaServer::new_with_policy(client.clone(), policy, 80);

    let down_doc = call(&server, "doctor", json!({})).await.unwrap();
    assert_eq!(down_doc.content.len(), 1);
    let doc_json: Value = serde_json::from_str(&down_doc.content[0].as_text().unwrap().text).unwrap();
    assert!(doc_json["daemon"].is_null());
    for (tool, args) in [
        ("left_mouse_down", json!({})),
        ("wait_for_stable", json!({"quiet_ms": 10, "timeout_ms": 20})),
        ("get_focused", json!({})),
        ("cursor_position", json!({})),
    ] {
        assert!(call(&server, tool, args).await.is_err(), "{tool} must fail closed while cuad is missing");
    }

    let gen1 = MockCuad::bind(&sock, "seat-kmscua", 42);
    let first_shot =
        call(&server, "switch_display", json!({"display":"HDMI-A-1", "max_side":80})).await.unwrap();
    assert_eq!(first_shot.content.len(), 1, "first live observation must not emit restart notice");
    assert!(first_shot.content[0].as_image().is_some());
    gen1.take();

    // Same-generation left_mouse_down + failed zoom (clearing View) + left_mouse_up still releases!
    call(&server, "left_mouse_down", json!({})).await.unwrap();
    assert!(call(&server, "zoom", json!({"region":[0,0,999,999]})).await.is_err());
    call(&server, "left_mouse_up", json!({})).await.unwrap();
    assert_eq!(gen1.take().len(), 3); // Status (handedness) + down + up

    // 2. Mere disappearance (unlink without rebind) invalidates View and emits NO restart notice.
    call(&server, "left_mouse_down", json!({})).await.unwrap();
    gen1.take();
    std::fs::remove_file(&sock).unwrap();
    let missing_err = call(&server, "click", json!({"x":5, "y":6})).await.unwrap_err();
    assert!(
        !missing_err.message.contains("replaced"),
        "mere disappearance must not claim replacement: {}",
        missing_err.message
    );

    // 3. Rebind with IDENTICAL build_id, uptime_s=0, and IDENTICAL layout_rev=42:
    //    - Held button from gen1 MUST NOT be released onto gen2 by left_mouse_up OR shutdown_cleanup!
    //    - Stale coordinates/keys/down are rejected with one-shot notice once!
    let gen2 = MockCuad::bind(&sock, "seat-kmscua", 42);
    let up_err = call(&server, "left_mouse_up", json!({})).await.unwrap_err();
    assert!(
        up_err.message.contains("cuad socket replaced. Use a fresh screenshot before input."),
        "{}",
        up_err.message
    );
    assert!(gen2.take().is_empty(), "replacement cuad must receive ZERO stale button releases!");

    // Notice was one-shot: follow-up rejected down before screenshot has NO duplicate notice,
    // and shutdown_cleanup sends ZERO releases to gen2!
    let down_before_shot = call(&server, "left_mouse_down", json!({})).await.unwrap_err();
    assert!(!down_before_shot.message.contains("cuad socket replaced"), "{}", down_before_shot.message);
    assert!(down_before_shot.message.contains("screenshot"), "{}", down_before_shot.message);
    assert!(gen2.take().is_empty());

    // 4. Rebind gen3 -> recovery via fresh `screenshot` on selected monitor HDMI-A-1 appends
    //    "cuad socket replaced. Use the new screenshot for input." AFTER the image at index 0!
    let gen3 = MockCuad::bind(&sock, "seat-kmscua", 42);
    let rec_shot = call(&server, "screenshot", json!({"max_side":80})).await.unwrap();
    assert_eq!(rec_shot.content.len(), 2);
    assert!(rec_shot.content[0].as_image().is_some(), "image must remain at content[0]");
    assert_eq!(
        rec_shot.content[1].as_text().unwrap().text,
        "cuad socket replaced. Use the new screenshot for input."
    );
    // Selected monitor HDMI-A-1 (SIDE) was preserved across turnover!
    let gen3_calls = gen3.take();
    assert!(
        gen3_calls.iter().any(|r| matches!(r, Request::Screenshot { region: Some(r), .. } if *r == SIDE)),
        "expected selected monitor crop to re-resolve on new cuad: {gen3_calls:?}"
    );
    // Subsequent click works and has no second notice.
    let ok_click = call(&server, "click", json!({"x":5, "y":6})).await.unwrap();
    assert_eq!(ok_click.content.len(), 1);
    assert_eq!(ok_click.content[0].as_text().unwrap().text, "OK");

    // 4b. Blocker #1: press + complete release on gen3 (`held == None`) -> rebind gen3b ->
    // fresh screenshot on gen3b -> duplicate `left_mouse_up` MUST fail without sending a raw
    // release to gen3b! Only a fresh `left_mouse_down` on gen3b re-enables `left_mouse_up`.
    call(&server, "left_mouse_down", json!({})).await.unwrap();
    call(&server, "left_mouse_up", json!({})).await.unwrap();
    gen3.take();
    let gen3b = MockCuad::bind(&sock, "seat-kmscua", 42);
    let shot_3b = call(&server, "screenshot", json!({"max_side":80})).await.unwrap();
    assert_eq!(shot_3b.content.len(), 2);
    gen3b.take();
    let dup_up = call(&server, "left_mouse_up", json!({})).await.unwrap_err();
    assert!(dup_up.message.contains("no left mouse button is held"), "{}", dup_up.message);
    assert!(gen3b.take().is_empty(), "duplicate up after turnover must send zero calls to gen3b");
    call(&server, "left_mouse_down", json!({})).await.unwrap();
    call(&server, "left_mouse_up", json!({})).await.unwrap();
    assert_eq!(gen3b.take().len(), 3); // Status + down + up

    // 4c. SF#13: Direct `shutdown_cleanup()` immediately after rebind with an outstanding hold
    // (before any follow-up tool call) reports failure and sends ZERO releases to replacement!
    let shut_dir = TempDir0700::new();
    let shut_sock = shut_dir.path().join("cuad.sock");
    let shut_a = MockCuad::bind(&shut_sock, "seat-kmscua", 11);
    let shut_server = CuaServer::new_with_policy(
        Arc::new(Client::new(&shut_sock)),
        SessionPolicy::from_status_with_sway(None, false),
        80,
    );
    call(&shut_server, "screenshot", json!({"max_side":80})).await.unwrap();
    call(&shut_server, "left_mouse_down", json!({})).await.unwrap();
    shut_a.take();
    let shut_b = MockCuad::bind(&shut_sock, "seat-kmscua", 11);
    assert!(shut_server.shutdown_cleanup().await.is_err());
    assert!(shut_b.take().is_empty(), "shutdown_cleanup after rebind must send zero releases to shut_b");

    // 4d. Blocker #2: CancellationToken (`context.ct`) cancellation while queued, before dispatch,
    // and mid-flight during replacement screenshot retains the one-shot notice and never publishes
    // an unseen View!
    async fn call_with_ct(
        server: &CuaServer,
        name: &str,
        args: Value,
        pre_cancelled: bool,
    ) -> Result<CallToolResult, ErrorData> {
        let (stream, _other) = tokio::io::duplex(64);
        let service = serve_directly(server.clone(), stream, None);
        let ctx = RequestContext::new(NumberOrString::Number(1), service.peer().clone());
        if pre_cancelled {
            ctx.ct.cancel();
        }
        let request =
            CallToolRequestParams::new(name.to_owned()).with_arguments(args.as_object().unwrap().clone());
        server.call_tool(request, ctx).await
    }
    let gen3c = MockCuad::bind(&sock, "seat-kmscua", 42);
    // Pre-cancelled replacement screenshot must NOT execute or touch gen3c!
    assert!(call_with_ct(&server, "screenshot", json!({"max_side":80}), true).await.is_err());
    assert!(gen3c.take().is_empty(), "pre-cancelled screenshot must emit zero calls to gen3c");

    // Mid-flight `ct.cancel()` AFTER `prepare_turn` observes gen3c and while `Screenshot` is in flight:
    // rmcp awaits `call_tool` to completion, which MUST return Err, invalidate the undelivered View,
    // and retain the one-shot replacement notice for the next completed turn!
    gen3c.delay_next_screenshot_ms(80);
    let (stream_m, _other_m) = tokio::io::duplex(64);
    let service_m = serve_directly(server.clone(), stream_m, None);
    let ctx_m = RequestContext::new(NumberOrString::Number(2), service_m.peer().clone());
    let ct_m = ctx_m.ct.clone();
    let srv_m = server.clone();
    let mid_shot = tokio::spawn(async move {
        let req = CallToolRequestParams::new("screenshot".to_owned())
            .with_arguments(json!({"max_side":80}).as_object().unwrap().clone());
        srv_m.call_tool(req, ctx_m).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    ct_m.cancel();
    assert!(mid_shot.await.unwrap().is_err());
    assert!(server.view().is_err(), "cancelled replacement screenshot must not leave View authorized");
    assert!(
        server.endpoint_state.lock().unwrap().pending_notice.is_some(),
        "cancelled replacement screenshot must retain pending_notice"
    );
    gen3c.take();

    // Notice was retained across both cancelled turns and arrives on the next completed screenshot!
    let delivered = call(&server, "screenshot", json!({"max_side":80})).await.unwrap();
    assert_eq!(delivered.content.len(), 2);
    assert_eq!(
        delivered.content[1].as_text().unwrap().text,
        "cuad socket replaced. Use the new screenshot for input."
    );
    gen3c.take();

    // Cancelled turn while queued behind `dispatch` lock executes nothing!
    let held_dispatch = server.dispatch.clone().lock_owned().await;
    let (stream_q, _other_q) = tokio::io::duplex(64);
    let service_q = serve_directly(server.clone(), stream_q, None);
    let ctx_q = RequestContext::new(NumberOrString::Number(9), service_q.peer().clone());
    let ct_q = ctx_q.ct.clone();
    let srv_q = server.clone();
    let queued = tokio::spawn(async move {
        let req = CallToolRequestParams::new("click".to_owned())
            .with_arguments(json!({"x":5,"y":6}).as_object().unwrap().clone());
        srv_q.call_tool(req, ctx_q).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    ct_q.cancel();
    assert!(queued.await.unwrap().is_err());
    drop(held_dispatch);
    assert!(gen3c.take().is_empty(), "queued cancelled click must never execute");

    // 5. Mid-batch socket swap after actions[0]: actions[1] is blocked by Client::with_expected_socket
    //    with ZERO requests reaching the replacement daemon, and outer batch appends one-shot notice!
    let next_slot: Arc<Mutex<Option<MockCuad>>> = Arc::new(Mutex::new(None));
    let gen4 = MockCuad::bind_with_hook(&sock, "seat-kmscua", 42, Some((sock.clone(), next_slot.clone())));
    let refresh = call(&server, "screenshot", json!({"max_side":80})).await.unwrap();
    assert_eq!(refresh.content.len(), 2); // consumes gen3->gen4 notice
    gen4.take();

    let batch_res = call(
        &server,
        "computer_batch",
        json!({"actions":[
            {"action":"click", "x":5, "y":6},
            {"action":"click", "x":10, "y":12}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(batch_res.is_error, Some(true));
    assert!(batch_res.content[0].as_text().unwrap().text.contains("actions[1] failed"));
    assert_eq!(
        batch_res.content.last().unwrap().as_text().unwrap().text,
        "cuad socket replaced. Use a fresh screenshot before input."
    );
    let gen5 = next_slot.lock().unwrap().take().expect("hook bound gen5");
    assert!(gen5.take().is_empty(), "mid-batch swap must send zero input to gen5");

    // 6. Attached PrivateDesktop replacement emits one-shot private replacement notice once.
    let pdir = TempDir0700::new();
    let psock = pdir.path().join("control.sock");
    let plistener = UnixListener::bind(&psock).unwrap();
    let phandle = std::thread::spawn(move || {
        for stream in plistener.incoming() {
            let Ok(mut s) = stream else { break };
            let mut body = Vec::new();
            if s.read_to_end(&mut body).unwrap_or(0) == 0 {
                break;
            }
            let args: Vec<String> = serde_json::from_slice(&body).unwrap();
            if args[0] == "info" {
                write!(s, "+{}", json!({"backend":"sway","width":320,"height":200})).unwrap();
            } else {
                write!(s, "+OK\n").unwrap();
            }
        }
    });
    let pdesk = Arc::new(PrivateDesktop::open(pdir.path()).unwrap());
    let pserver = CuaServer::new(pdesk, 80);
    drop(UnixStream::connect(&psock).unwrap());
    phandle.join().unwrap();
    std::fs::remove_file(&psock).unwrap();
    let _preplaced = UnixListener::bind(&psock).unwrap();

    let perr1 = call(&pserver, "get_focused", json!({})).await.unwrap_err();
    assert!(
        perr1.message.contains("Private desktop replaced. Reconnect MCP to the intended session."),
        "{}",
        perr1.message
    );
    let perr2 = call(&pserver, "get_focused", json!({})).await.unwrap_err();
    assert!(
        !perr2.message.contains("Reconnect MCP to the intended session."),
        "private notice must fire only once: {}",
        perr2.message
    );
    // SF#6: PrivateDesktop::doctor reports unavailable capabilities after socket replacement,
    // AND recreating the entire private DIR with a new directory inode ALSO emits the one-shot notice!
    let pdoc = call(&pserver, "doctor", json!({})).await.unwrap();
    let pdoc_json: Value = serde_json::from_str(&pdoc.content[0].as_text().unwrap().text).unwrap();
    assert_eq!(pdoc_json["can_input"], false);
    assert_eq!(pdoc_json["can_screenshot"], false);
    assert!(pdoc_json["daemon"].is_null());

    let pdir2 = TempDir0700::new();
    let sub_dir = pdir2.path().join("sess");
    let mut db = std::fs::DirBuilder::new();
    db.mode(0o700);
    db.create(&sub_dir).unwrap();
    let psock2 = sub_dir.join("control.sock");
    let plistener2 = UnixListener::bind(&psock2).unwrap();
    let phandle2 = std::thread::spawn(move || {
        for stream in plistener2.incoming() {
            let Ok(mut s) = stream else { break };
            let mut body = Vec::new();
            if s.read_to_end(&mut body).unwrap_or(0) == 0 {
                break;
            }
            write!(s, "+{}", json!({"backend":"sway","width":320,"height":200})).unwrap();
        }
    });
    let pdesk2 = Arc::new(PrivateDesktop::open(&sub_dir).unwrap());
    let pserver2 = CuaServer::new(pdesk2, 80);
    drop(UnixStream::connect(&psock2).unwrap());
    phandle2.join().unwrap();
    std::fs::remove_dir_all(&sub_dir).unwrap();
    db.create(&sub_dir).unwrap();
    let _precreated_sock = UnixListener::bind(&psock2).unwrap();
    let dir_rep_err = call(&pserver2, "get_focused", json!({})).await.unwrap_err();
    assert!(
        dir_rep_err.message.contains("Private desktop replaced. Reconnect MCP to the intended session."),
        "recreated private DIR must emit one-shot replacement notice: {}",
        dir_rep_err.message
    );

    // 7. SF#5: Dropping a B turn while `prepare_turn` awaits `left_button.lock().await` behind
    // an in-flight delayed A `left_mouse_down` does NOT prematurely commit `ep.pin`, so the next
    // B turn completes reset and clears A's stale hold!
    let delay_dir = TempDir0700::new();
    let delay_sock = delay_dir.path().join("cuad.sock");
    let delay_listener = UnixListener::bind(&delay_sock).unwrap();
    let (down_entered_tx, down_entered_rx) = tokio::sync::oneshot::channel();
    let (release_down_tx, release_down_rx) = std::sync::mpsc::channel::<()>();
    let delay_handle = std::thread::spawn(move || {
        let mut entered = Some(down_entered_tx);
        for _ in 0..2 {
            let (mut stream, _) = delay_listener.accept().unwrap();
            let raw = read_json_frame(&mut stream).unwrap();
            let req: Request = serde_json::from_slice(&raw).unwrap();
            let data = match req {
                Request::Status => json!({
                    "layout_rev": 1, "seat": "seat-kmscua", "version": "test",
                    "build_id": "same", "build": "test (same)", "uptime_s": 0, "requests_served": 0,
                    "pointer_device": "kmscua@seat-kmscua absolute pointer",
                    "keyboard_device": "k", "pen_device": "", "cursor_supported": true,
                    "desktop": {"x":0,"y":0,"width":80,"height":60}, "displays": []
                }),
                Request::PointerButton { down: true, .. } => {
                    if let Some(tx) = entered.take() {
                        let _ = tx.send(());
                    }
                    let _ = release_down_rx.recv_timeout(std::time::Duration::from_secs(2));
                    json!({})
                }
                _ => json!({}),
            };
            let header = Header { ok: true, error: None, data, bytes: 0 };
            let _ = write_frame(&mut stream, &serde_json::to_vec(&header).unwrap(), &[]);
        }
    });
    let delay_srv = CuaServer::new_with_policy(
        Arc::new(Client::new(&delay_sock)),
        SessionPolicy::from_status_with_sway(None, false),
        80,
    );
    // Drop A's `left_mouse_down` caller right after the detached spawn enters `PointerButton(down: true)`.
    tokio::select! {
        _ = call(&delay_srv, "left_mouse_down", json!({})) => panic!("expected A down to stay blocked"),
        _ = down_entered_rx => {}
    }
    // Rebind delay_sock to B while A's detached press task STILL holds `left_button.lock().await`!
    let delay_b = MockCuad::bind(&delay_sock, "seat-kmscua", 7);
    // Start B's `screenshot` and drop it after 15ms while `prepare_turn` is blocked on `left_button`!
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(15),
        call(&delay_srv, "screenshot", json!({"max_side":80})),
    )
    .await;
    // Unblock A's delayed reply and wait for A's detached press task to finish.
    let _ = release_down_tx.send(());
    delay_handle.join().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    // Now B's next screenshot MUST complete reset, deliver the one-shot notice, and allow a fresh B press!
    let b_shot = call(&delay_srv, "screenshot", json!({"max_side":80})).await.unwrap();
    assert_eq!(b_shot.content.len(), 2, "reset + notice must still fire after interrupted B observation");
    call(&delay_srv, "left_mouse_down", json!({})).await.unwrap();
    call(&delay_srv, "left_mouse_up", json!({})).await.unwrap();
    drop(delay_b);

    // 8. R2 B2a: When a non-image turn (`doctor`) already consumed the A->B notice and the first B
    // screenshot is cancelled during capture, `needs_frame_after_turnover` MUST stay true so raw
    // `left_mouse_down` sends ZERO presses to B until a screenshot turn actually commits!
    let r2_dir = TempDir0700::new();
    let r2_sock = r2_dir.path().join("cuad.sock");
    let r2_a = MockCuad::bind(&r2_sock, "seat-kmscua", 1);
    let r2_srv = CuaServer::new_with_policy(
        Arc::new(Client::new(&r2_sock)),
        SessionPolicy::from_status_with_sway(None, false),
        80,
    );
    call(&r2_srv, "screenshot", json!({"max_side":80})).await.unwrap();
    drop(r2_a);
    let r2_b = MockCuad::bind(&r2_sock, "seat-kmscua", 2);
    // `doctor` consumes the one-shot A->B notice while leaving `needs_frame_after_turnover = true`.
    let r2_doc = call(&r2_srv, "doctor", json!({})).await.unwrap();
    assert_eq!(r2_doc.content.len(), 2);
    r2_b.take();

    // Cancel B's first screenshot mid-capture (and ensure capture finishes before turn returns Err
    // by cancelling right after capture completes or during capture).
    r2_b.delay_next_screenshot_ms(80);
    let (s_b2a, _o_b2a) = tokio::io::duplex(64);
    let svc_b2a = serve_directly(r2_srv.clone(), s_b2a, None);
    let ctx_b2a = RequestContext::new(NumberOrString::Number(21), svc_b2a.peer().clone());
    let ct_b2a = ctx_b2a.ct.clone();
    let srv_b2a = r2_srv.clone();
    let cancel_shot = tokio::spawn(async move {
        let req = CallToolRequestParams::new("screenshot".to_owned())
            .with_arguments(json!({"max_side":80}).as_object().unwrap().clone());
        srv_b2a.call_tool(req, ctx_b2a).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    ct_b2a.cancel();
    assert!(cancel_shot.await.unwrap().is_err());
    r2_b.take();
    // Raw `left_mouse_down` MUST still be rejected with ZERO calls to B!
    assert!(call(&r2_srv, "left_mouse_down", json!({})).await.is_err());
    assert!(r2_b.take().is_empty(), "cancelled B screenshot after doctor must not enable left_mouse_down");

    // Once a B screenshot commits, `left_mouse_down` and `left_mouse_up` work again.
    call(&r2_srv, "screenshot", json!({"max_side":80})).await.unwrap();
    call(&r2_srv, "left_mouse_down", json!({})).await.unwrap();
    call(&r2_srv, "left_mouse_up", json!({})).await.unwrap();
    r2_b.take();

    // 9. R2 B2b: Cancelling `computer_batch` `[wait, click]` during `wait` aborts the wait and
    // NEVER executes `click`!
    let (s_b2b, _o_b2b) = tokio::io::duplex(64);
    let svc_b2b = serve_directly(r2_srv.clone(), s_b2b, None);
    let ctx_b2b = RequestContext::new(NumberOrString::Number(22), svc_b2b.peer().clone());
    let ct_b2b = ctx_b2b.ct.clone();
    let srv_b2b = r2_srv.clone();
    let batch_fut = tokio::spawn(async move {
        let req = CallToolRequestParams::new("computer_batch".to_owned()).with_arguments(
            json!({"actions":[
                {"action":"wait", "duration": 5.0},
                {"action":"click", "x": 5, "y": 6}
            ]})
            .as_object()
            .unwrap()
            .clone(),
        );
        srv_b2b.call_tool(req, ctx_b2b).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    ct_b2b.cancel();
    assert!(batch_fut.await.unwrap().is_err());
    assert!(
        r2_b.take().is_empty(),
        "cancelled computer_batch during wait must emit ZERO screenshot or click calls"
    );

    // 10. R2 SF5: Barrier at the start of the spawned button task (`left_mouse_up` AND failed
    // pinned `left_mouse_down` across turnover): dropping caller A while paused at the spawned-task
    // barrier keeps `OwnedMutexGuard` serialized ahead of B's reset, never releases B's subsequent
    // press, and never leaves a dead-generation A hold blocking B!
    call(&r2_srv, "left_mouse_down", json!({})).await.unwrap();
    r2_b.take();
    let up_barrier = r2_srv.install_spawned_button_barrier();
    // Drop caller A right after the spawned `left_mouse_up` task hits `up_barrier`!
    tokio::select! {
        _ = call(&r2_srv, "left_mouse_up", json!({})) => panic!("expected up barrier to hold"),
        _ = up_barrier.entered.notified() => {}
    }
    drop(r2_b);
    let r2_c = MockCuad::bind(&r2_sock, "seat-kmscua", 3);
    // Spawn B/C screenshot + press concurrently while A's detached `up` is still at the barrier:
    let srv_c = r2_srv.clone();
    let c_flow = tokio::spawn(async move {
        call(&srv_c, "screenshot", json!({"max_side":80})).await.unwrap();
        call(&srv_c, "left_mouse_down", json!({})).await.unwrap();
    });
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    up_barrier.resume.notify_waiters();
    c_flow.await.unwrap();
    // Verify C received only Status + Screenshot + Status(policy) + PointerButton(down:true) — ZERO `down:false`!
    let c_calls = r2_c.take();
    assert!(
        !c_calls.iter().any(|r| matches!(r, Request::PointerButton { down: false, .. })),
        "old detached left_mouse_up must never release replacement hold: {c_calls:?}"
    );
    call(&r2_srv, "left_mouse_up", json!({})).await.unwrap();
    r2_c.take();

    // Symmetric `left_mouse_down` barrier case: drop A caller at spawned barrier, rebind socket to D
    // BEFORE A's spawned `down` checks/sends so both `down` and any compensation fail pin check;
    // D's screenshot + `left_mouse_down` must NOT be blocked by a dead-generation hold!
    let down_barrier = r2_srv.install_spawned_button_barrier();
    tokio::select! {
        _ = call(&r2_srv, "left_mouse_down", json!({})) => panic!("expected down barrier to hold"),
        _ = down_barrier.entered.notified() => {}
    }
    drop(r2_c);
    let r2_d = MockCuad::bind(&r2_sock, "seat-kmscua", 4);
    down_barrier.resume.notify_waiters();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(r2_d.take().is_empty(), "stale generation down must send zero calls to D");
    call(&r2_srv, "screenshot", json!({"max_side":80})).await.unwrap();
    call(&r2_srv, "left_mouse_down", json!({})).await.unwrap();
    call(&r2_srv, "left_mouse_up", json!({})).await.unwrap();

    // 11. R3 B1 & R4 Nit 1: Cancelling `press_key` (`repeat: 100`) deterministically once the
    // first key arrives at MockCuad stops immediately after that single call (no 99 extra sends)!
    r2_d.take();
    let key_gate = r2_d.hold_next_key();
    let (s_r3k, _o_r3k) = tokio::io::duplex(64);
    let svc_r3k = serve_directly(r2_srv.clone(), s_r3k, None);
    let ctx_r3k = RequestContext::new(NumberOrString::Number(31), svc_r3k.peer().clone());
    let ct_r3k = ctx_r3k.ct.clone();
    let srv_r3k = r2_srv.clone();
    let key_fut = tokio::spawn(async move {
        let req = CallToolRequestParams::new("press_key".to_owned())
            .with_arguments(json!({"key":"a", "repeat": 100}).as_object().unwrap().clone());
        srv_r3k.call_tool(req, ctx_r3k).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), key_gate.received.notified())
        .await
        .expect("timed out waiting for first key arrival");
    ct_r3k.cancel();
    key_gate.release();
    assert!(key_fut.await.unwrap().is_err());
    let key_calls = r2_d.take();
    assert_eq!(key_calls.len(), 1, "cancelled repeat=100 press_key must stop after 1 send: {key_calls:?}");

    // 12. R3 B2: Cancelling `left_mouse_down` while paused at the spawned-task barrier on the SAME
    // listener clears the reservation without sending `down` or `up`, leaving zero button calls!
    let same_down_barrier = r2_srv.install_spawned_button_barrier();
    let (s_r3b, _o_r3b) = tokio::io::duplex(64);
    let svc_r3b = serve_directly(r2_srv.clone(), s_r3b, None);
    let ctx_r3b = RequestContext::new(NumberOrString::Number(32), svc_r3b.peer().clone());
    let ct_r3b = ctx_r3b.ct.clone();
    let srv_r3b = r2_srv.clone();
    let down_fut = tokio::spawn(async move {
        let req = CallToolRequestParams::new("left_mouse_down".to_owned()).with_arguments(Default::default());
        srv_r3b.call_tool(req, ctx_r3b).await
    });
    same_down_barrier.entered.notified().await;
    ct_r3b.cancel();
    same_down_barrier.resume.notify_waiters();
    assert!(down_fut.await.unwrap().is_err());
    let post_cancel_calls = r2_d.take();
    assert!(
        !post_cancel_calls.iter().any(|r| matches!(r, Request::PointerButton { .. })),
        "cancelled pre-send left_mouse_down must send ZERO PointerButton calls: {post_cancel_calls:?}"
    );
    // Reservation was cleared, so a normal press + release on the same listener still works:
    call(&r2_srv, "left_mouse_down", json!({})).await.unwrap();
    call(&r2_srv, "left_mouse_up", json!({})).await.unwrap();
    drop(r2_d);

    // 13. R3 B3: Temporary socket alias absence preserves a held button for same-inode recovery
    // (both `left_mouse_up` retry and `shutdown_cleanup`), blocks new presses while missing,
    // and retires with zero releases if a different replacement listener binds instead!
    let alias_dir = TempDir0700::new();
    let real_a_path = alias_dir.path().join("real-a.sock");
    let alias_path = alias_dir.path().join("cuad.sock");
    let real_a = MockCuad::bind(&real_a_path, "seat-kmscua", 10);
    std::fs::hard_link(&real_a_path, &alias_path).unwrap();
    let alias_srv = CuaServer::new_with_policy(
        Arc::new(Client::new(&alias_path)),
        SessionPolicy::from_status_with_sway(None, false),
        80,
    );
    call(&alias_srv, "screenshot", json!({"max_side":80})).await.unwrap();
    call(&alias_srv, "left_mouse_down", json!({})).await.unwrap();
    real_a.take();

    // Temporarily unlink the socket alias while `real_a` stays alive:
    std::fs::remove_file(&alias_path).unwrap();
    assert!(call(&alias_srv, "left_mouse_up", json!({})).await.is_err());
    assert!(call(&alias_srv, "left_mouse_down", json!({})).await.is_err());
    assert!(real_a.take().is_empty());

    // Restore the alias to the VERY SAME listener inode -> `left_mouse_up` recovers and releases A!
    std::fs::hard_link(&real_a_path, &alias_path).unwrap();
    call(&alias_srv, "left_mouse_up", json!({})).await.unwrap();
    let recovered_calls = real_a.take();
    assert_eq!(recovered_calls.len(), 1, "expected 1 release on same-inode recovery: {recovered_calls:?}");
    assert!(matches!(recovered_calls[0], Request::PointerButton { down: false, .. }));

    // Same-inode recovery for `shutdown_cleanup` after temporary absence during/after press:
    call(&alias_srv, "screenshot", json!({"max_side":80})).await.unwrap();
    call(&alias_srv, "left_mouse_down", json!({})).await.unwrap();
    real_a.take();
    std::fs::remove_file(&alias_path).unwrap();
    assert!(call(&alias_srv, "left_mouse_up", json!({})).await.is_err());
    std::fs::hard_link(&real_a_path, &alias_path).unwrap();
    alias_srv.shutdown_cleanup().await.unwrap();
    let shut_recovered = real_a.take();
    assert_eq!(shut_recovered.len(), 1);
    assert!(matches!(shut_recovered[0], Request::PointerButton { down: false, .. }));

    // Conversely, if a DIFFERENT replacement daemon binds after temporary absence, zero releases reach it!
    let alias_srv2 = CuaServer::new_with_policy(
        Arc::new(Client::new(&alias_path)),
        SessionPolicy::from_status_with_sway(None, false),
        80,
    );
    call(&alias_srv2, "screenshot", json!({"max_side":80})).await.unwrap();
    call(&alias_srv2, "left_mouse_down", json!({})).await.unwrap();
    std::fs::remove_file(&alias_path).unwrap();
    assert!(call(&alias_srv2, "left_mouse_up", json!({})).await.is_err());
    drop(real_a);
    let rep_b = MockCuad::bind(&alias_path, "seat-kmscua", 11);
    assert!(call(&alias_srv2, "left_mouse_up", json!({})).await.is_err());
    assert!(rep_b.take().is_empty(), "replacement daemon after outage must receive zero releases");
    drop(rep_b);
}
