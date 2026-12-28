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

struct TempDir0700(std::path::PathBuf);
impl TempDir0700 {
    fn new(tag: &str) -> Self {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        for _ in 0..256 {
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let p = std::path::Path::new("/tmp").join(format!("cua-sky-{tag}-{}-{n}", std::process::id()));
            let mut b = std::fs::DirBuilder::new();
            std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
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

#[tokio::test]
async fn cuad_and_private_socket_pins_emit_one_shot_notice_and_block_cross_generation_input() {
    use kmscua::{read_json_frame, write_frame, Client, Header};
    use kmscua_desktop::private_desktop::PrivateDesktop;
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
        next_screenshot_delay_ms: Arc<AtomicU64>,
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
            swap_after_click: Option<(std::path::PathBuf, Arc<Mutex<Option<MockCuad>>>)>,
        ) -> Self {
            let _ = std::fs::remove_file(path);
            let listener = UnixListener::bind(path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let calls = Arc::new(Mutex::new(Vec::new()));
            let delay = Arc::new(AtomicU64::new(0));
            let key_gate: Arc<Mutex<Option<KeyGate>>> = Arc::new(Mutex::new(None));
            let (s_bg, c_bg, d_bg, k_bg) = (stop.clone(), calls.clone(), delay.clone(), key_gate.clone());
            let handle = std::thread::spawn(move || {
                while !s_bg.load(Ordering::Acquire) {
                    let mut stream = match listener.accept() {
                        Ok((s, _)) => s,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                            continue;
                        }
                        Err(_) => break,
                    };
                    stream.set_nonblocking(false).unwrap();
                    if s_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(raw) = read_json_frame(&mut stream) else { continue };
                    let req: Request = serde_json::from_slice(&raw).unwrap();
                    c_bg.lock().unwrap().push(req.clone());
                    let inner = match &req {
                        Request::Guarded { action, .. } => action.as_ref(),
                        other => other,
                    };
                    let mut payload = Vec::new();
                    let data = match inner {
                        Request::Status => json!({
                            "layout_rev": rev, "seat": seat, "version": "test",
                            "build_id": "same-build", "build": "test (same-build)",
                            "uptime_s": 0, "requests_served": 0,
                            "pointer_device": if seat == "seat0" { "kmscua absolute pointer" } else { "kmscua@seat-kmscua absolute pointer" },
                            "keyboard_device": "keyboard", "pen_device": "stylus",
                            "cursor_supported": true,
                            "desktop": {"x":0,"y":0,"width":416,"height":160},
                            "displays": [{
                                "name":"HDMI-A-1", "crtc_id":1, "connector_id":2, "active":true, "primary":true,
                                "x":0, "y":0, "width":320, "height":192, "refresh_hz":60,
                                "desktop":SIDE, "scale":2.0
                            }]
                        }),
                        Request::Screenshot { region, max_side, .. } => {
                            let ms = d_bg.swap(0, Ordering::AcqRel);
                            if ms > 0 {
                                std::thread::sleep(std::time::Duration::from_millis(ms));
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
                            if let Some(kg) = k_bg.lock().unwrap().take() {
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
                    if matches!(inner, Request::Click { .. }) {
                        if let Some((ref sock_p, ref slot)) = swap_after_click {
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
            Self {
                stop,
                calls,
                next_screenshot_delay_ms: delay,
                next_key_gate: key_gate,
                handle: Some(handle),
            }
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

    // 1. Missing socket -> doctor reports daemon:null with backend/tier, other tools fail closed.
    let dir = TempDir0700::new("cuad");
    let sock = dir.path().join("cuad.sock");
    let server = CuaServer::new_with_policy(
        Arc::new(Client::new(&sock)),
        SessionPolicy::from_status_with_sway(None, false),
        80,
    );
    let doc_json: Value = serde_json::from_str(
        &call(&server, "doctor", json!({})).await.unwrap().content[0].as_text().unwrap().text,
    )
    .unwrap();
    assert_eq!((doc_json["backend"].as_str(), doc_json["tier"].as_u64()), (Some("kms"), Some(1)));
    assert!(doc_json["daemon"].is_null());
    for (tool, args) in
        [("left_mouse_down", json!({})), ("get_focused", json!({})), ("cursor_position", json!({}))]
    {
        assert!(call(&server, tool, args).await.is_err(), "{tool} must fail while socket is missing");
    }

    // 2. First live observation is silent; disappearance invalidates without replacement notice.
    let gen1 = MockCuad::bind(&sock, "seat-kmscua", 42);
    let first = call(&server, "switch_display", json!({"display":"HDMI-A-1", "max_side":80})).await.unwrap();
    assert_eq!(first.content.len(), 1);
    gen1.take();
    call(&server, "left_mouse_down", json!({})).await.unwrap();
    assert!(call(&server, "zoom", json!({"region":[0,0,999,999]})).await.is_err());
    call(&server, "left_mouse_up", json!({})).await.unwrap();
    call(&server, "left_mouse_down", json!({})).await.unwrap();
    std::fs::remove_file(&sock).unwrap();
    let miss = call(&server, "click", json!({"x":5, "y":6})).await.unwrap_err();
    assert!(!miss.message.contains("replaced"), "{}", miss.message);

    // 3. Rebind emits one-shot notice once and sends ZERO stale releases to gen2.
    let gen2 = MockCuad::bind(&sock, "seat-kmscua", 42);
    let up_err = call(&server, "left_mouse_up", json!({})).await.unwrap_err();
    assert!(up_err.message.contains("cuad socket replaced. Use a fresh screenshot before input."));
    assert!(gen2.take().is_empty());
    let down_err = call(&server, "left_mouse_down", json!({})).await.unwrap_err();
    assert!(!down_err.message.contains("cuad socket replaced"));
    assert!(gen2.take().is_empty());

    // 4. Recovery via fresh screenshot preserves selected monitor crop & appends new-shot notice.
    let gen3 = MockCuad::bind(&sock, "seat-kmscua", 42);
    let rec = call(&server, "screenshot", json!({"max_side":80})).await.unwrap();
    assert_eq!(rec.content.len(), 2);
    assert!(rec.content[0].as_image().is_some());
    assert_eq!(
        rec.content[1].as_text().unwrap().text,
        "cuad socket replaced. Use the new screenshot for input."
    );
    assert!(gen3
        .take()
        .iter()
        .any(|r| matches!(r, Request::Screenshot { region: Some(r), .. } if *r == SIDE)));
    // Duplicate left_mouse_up after turnover rejected without sending to replacement.
    let dup_up = call(&server, "left_mouse_up", json!({})).await.unwrap_err();
    assert!(dup_up.message.contains("no left mouse button is held"), "{}", dup_up.message);
    assert!(gen3.take().is_empty());

    // 5. Cancellation: mid-flight replacement screenshot retains notice & invalidates View;
    // repeat=100 press_key stops after 1 send; computer_batch [wait, click] sends zero clicks.
    let gen4 = MockCuad::bind(&sock, "seat-kmscua", 42);
    gen4.delay_next_screenshot_ms(80);
    let (sm, _om) = tokio::io::duplex(64);
    let svcm = serve_directly(server.clone(), sm, None);
    let ctxm = RequestContext::new(NumberOrString::Number(2), svcm.peer().clone());
    let ctm = ctxm.ct.clone();
    let srvm = server.clone();
    let mid = tokio::spawn(async move {
        let req = CallToolRequestParams::new("screenshot".to_owned())
            .with_arguments(json!({"max_side":80}).as_object().unwrap().clone());
        srvm.call_tool(req, ctxm).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    ctm.cancel();
    assert!(mid.await.unwrap().is_err());
    assert!(server.view().is_err());
    let delivered = call(&server, "screenshot", json!({"max_side":80})).await.unwrap();
    assert_eq!(delivered.content.len(), 2);
    gen4.take();

    let key_gate = gen4.hold_next_key();
    let (sk, _ok) = tokio::io::duplex(64);
    let svck = serve_directly(server.clone(), sk, None);
    let ctxk = RequestContext::new(NumberOrString::Number(3), svck.peer().clone());
    let ctk = ctxk.ct.clone();
    let srvk = server.clone();
    let kf = tokio::spawn(async move {
        let req = CallToolRequestParams::new("press_key".to_owned())
            .with_arguments(json!({"key":"a", "repeat": 100}).as_object().unwrap().clone());
        srvk.call_tool(req, ctxk).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), key_gate.received.notified()).await.unwrap();
    ctk.cancel();
    key_gate.release();
    assert!(kf.await.unwrap().is_err());
    assert_eq!(gen4.take().len(), 1);

    let (sb, _ob) = tokio::io::duplex(64);
    let svcb = serve_directly(server.clone(), sb, None);
    let ctxb = RequestContext::new(NumberOrString::Number(4), svcb.peer().clone());
    let ctb = ctxb.ct.clone();
    let srvb = server.clone();
    let bf = tokio::spawn(async move {
        let req = CallToolRequestParams::new("computer_batch".to_owned()).with_arguments(
            json!({"actions":[{"action":"wait","duration":5.0},{"action":"click","x":5,"y":6}]})
                .as_object()
                .unwrap()
                .clone(),
        );
        srvb.call_tool(req, ctxb).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    ctb.cancel();
    assert!(bf.await.unwrap().is_err());
    assert!(gen4.take().is_empty());

    // 6. Mid-batch socket swap blocks actions[1] with zero calls reaching replacement.
    let next_slot: Arc<Mutex<Option<MockCuad>>> = Arc::new(Mutex::new(None));
    let _gen5 = MockCuad::bind_with_hook(&sock, "seat-kmscua", 42, Some((sock.clone(), next_slot.clone())));
    call(&server, "screenshot", json!({"max_side":80})).await.unwrap();
    let batch = call(
        &server,
        "computer_batch",
        json!({"actions":[{"action":"click","x":5,"y":6},{"action":"click","x":10,"y":12}]}),
    )
    .await
    .unwrap();
    assert_eq!(batch.is_error, Some(true));
    assert_eq!(
        batch.content.last().unwrap().as_text().unwrap().text,
        "cuad socket replaced. Use a fresh screenshot before input."
    );
    assert!(next_slot.lock().unwrap().take().unwrap().take().is_empty());

    // 7. Temporary socket alias absence recovers on same inode and retires on replacement.
    let alias_dir = TempDir0700::new("alias");
    let real_p = alias_dir.path().join("real.sock");
    let alias_p = alias_dir.path().join("cuad.sock");
    let real_a = MockCuad::bind(&real_p, "seat-kmscua", 10);
    std::fs::hard_link(&real_p, &alias_p).unwrap();
    let alias_srv = CuaServer::new_with_policy(
        Arc::new(Client::new(&alias_p)),
        SessionPolicy::from_status_with_sway(None, false),
        80,
    );
    call(&alias_srv, "screenshot", json!({"max_side":80})).await.unwrap();
    call(&alias_srv, "left_mouse_down", json!({})).await.unwrap();
    real_a.take();
    std::fs::remove_file(&alias_p).unwrap();
    assert!(call(&alias_srv, "left_mouse_up", json!({})).await.is_err());
    std::fs::hard_link(&real_p, &alias_p).unwrap();
    call(&alias_srv, "left_mouse_up", json!({})).await.unwrap();
    assert!(matches!(real_a.take().as_slice(), [Request::PointerButton { down: false, .. }]));
    // Shutdown cleanup after rebind sends zero releases to replacement.
    call(&alias_srv, "left_mouse_down", json!({})).await.unwrap();
    drop(real_a);
    let rep_b = MockCuad::bind(&alias_p, "seat-kmscua", 11);
    assert!(alias_srv.shutdown_cleanup().await.is_err());
    assert!(rep_b.take().is_empty());

    // 8. Attached PrivateDesktop socket replacement emits one-shot PrivateReplaced once & unavailable doctor.
    let pdir = TempDir0700::new("priv");
    let psock = pdir.path().join("control.sock");
    let pl = UnixListener::bind(&psock).unwrap();
    let ph = std::thread::spawn(move || {
        for s in pl.incoming() {
            let Ok(mut s) = s else { break };
            let mut body = Vec::new();
            if s.read_to_end(&mut body).unwrap_or(0) == 0 {
                break;
            }
            write!(s, "+{}", json!({"backend":"sway","width":320,"height":200})).unwrap();
        }
    });
    let pdesk = Arc::new(PrivateDesktop::open(pdir.path()).unwrap());
    assert_eq!(pdesk.backend_info(), kmscua_desktop::BackendInfo::SWAY);
    let pserver = CuaServer::new(pdesk, 80);
    drop(UnixStream::connect(&psock).unwrap());
    ph.join().unwrap();
    std::fs::remove_file(&psock).unwrap();
    let _prep = UnixListener::bind(&psock).unwrap();

    let perr1 = call(&pserver, "get_focused", json!({})).await.unwrap_err();
    assert!(perr1.message.contains("Private desktop replaced. Reconnect MCP to the intended session."));
    let perr2 = call(&pserver, "get_focused", json!({})).await.unwrap_err();
    assert!(!perr2.message.contains("Reconnect MCP to the intended session."));
    let pdoc: Value = serde_json::from_str(
        &call(&pserver, "doctor", json!({})).await.unwrap().content[0].as_text().unwrap().text,
    )
    .unwrap();
    assert_eq!(
        (pdoc["backend"].as_str(), pdoc["tier"].as_u64(), pdoc["can_input"].as_bool()),
        (Some("sway"), Some(1), Some(false))
    );
}

#[tokio::test]
async fn lazy_private_backend_gates_cancellation_rollback_sticky_failures_doctor_and_hints() {
    use crate::lazy_private::{posix_shell_quote, LazyPrivateBackend, LazyPrivateConfig};
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    async fn call_lazy(server: &CuaServer, name: &str, args: Value) -> Result<CallToolResult, ErrorData> {
        let (stream, _other) = tokio::io::duplex(64);
        let service = serve_directly(server.clone(), stream, None);
        let ctx = RequestContext::new(NumberOrString::Number(1), service.peer().clone());
        let req =
            CallToolRequestParams::new(name.to_owned()).with_arguments(args.as_object().unwrap().clone());
        server.call_tool(req, ctx).await
    }

    let sandbox = TempDir0700::new("lzmcp");
    let helper_dir = sandbox.path().join("lib with 'quote'");
    let state_dir = sandbox.path().join("state");
    std::fs::create_dir_all(&helper_dir).unwrap();
    std::fs::set_permissions(&helper_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let ctrl_path = helper_dir.join("control");
    std::fs::write(&ctrl_path, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&ctrl_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let fake_start = format!(
        r#"#!/usr/bin/env python3
import array, json, os, pathlib, select, shutil, socket, struct, sys, threading, time

STATE = pathlib.Path({state_str:?})
mode = (STATE / "mode").read_text().strip() if (STATE / "mode").is_file() else "normal"
with (STATE / "spawns.log").open("a") as f:
    f.write(f"{{os.getpid()}} {{mode}}\n")

in_fd, ready_fd = os.dup(0), os.dup(1)
os.set_inheritable(in_fd, False); os.set_inheritable(ready_fd, False)
dn = os.open(os.devnull, os.O_RDONLY); os.dup2(dn, 0); os.close(dn); os.dup2(2, 1)

width, height = 320, 200
tablet, xwayland = "--tablet" in sys.argv, "--xwayland" in sys.argv
if "--size" in sys.argv:
    w_s, h_s = sys.argv[sys.argv.index("--size") + 1].lower().split("x")
    width, height = int(w_s), int(h_s)

stop_evt = threading.Event()
def _watch_eof():
    p = select.poll(); p.register(in_fd, select.POLLIN | select.POLLHUP | select.POLLERR)
    while not stop_evt.is_set():
        if p.poll(50): stop_evt.set(); return
threading.Thread(target=_watch_eof, daemon=True).start()

if mode == "hold_pre_ready":
    (STATE / "pre_ready.reached").write_text(str(os.getpid()))
    while (STATE / "pre_ready.hold").exists() and not stop_evt.is_set(): time.sleep(0.01)
    if stop_evt.is_set():
        (STATE / "rolled_back.ok").write_text(str(os.getpid())); os.close(ready_fd); sys.exit(0)
if mode == "exit_before_ready": os.close(ready_fd); sys.exit(1)
if mode == "bad_ready_json":
    os.write(ready_fd, b"{{bad\n"); os.close(ready_fd)
    while not stop_evt.is_set(): time.sleep(0.01)
    sys.exit(0)
if mode == "oversized_ready":
    os.write(ready_fd, b"x" * 5000 + b"\n"); os.close(ready_fd)
    while not stop_evt.is_set(): time.sleep(0.01)
    sys.exit(0)

sdir = pathlib.Path(f"/tmp/cua-fakes-{{os.getpid()}}")
os.mkdir(sdir, 0o700); (STATE / "last_sdir").write_text(str(sdir))
ctrl = socket.socket(socket.AF_UNIX); ctrl.bind(str(sdir / "control.sock")); os.chmod(sdir / "control.sock", 0o600); ctrl.listen(8)
wl_p = sdir / "wayland-0"
wl = socket.socket(socket.AF_UNIX); wl.bind(str(wl_p)); os.chmod(wl_p, 0o600); wl.listen(4)

def _ws(s): b = s.encode() + b"\0"; return struct.pack("=I", len(b)) + b.ljust((len(b) + 3) & ~3, b"\0")
def _wm(o, op, body=b""): return struct.pack("=II", o, ((8 + len(body)) << 16) | op) + body

def _serve_wl():
    wl.setblocking(False)
    while not stop_evt.is_set():
        if not select.select([wl], [], [], 0.03)[0]: continue
        try: conn, _ = wl.accept()
        except OSError: continue
        with conn:
            conn.settimeout(1.0); reg_id = mgr_id = f_id = None; buf = bytearray()
            while not stop_evt.is_set():
                try: msg, anc, _, _ = conn.recvmsg(4096, socket.CMSG_SPACE(16))
                except OSError: break
                for lvl, typ, cd in anc:
                    if lvl == socket.SOL_SOCKET and typ == socket.SCM_RIGHTS:
                        arr = array.array("i"); arr.frombytes(cd[:len(cd) - (len(cd) % arr.itemsize)])
                        for fd in arr: os.close(fd)
                if not msg: break
                buf.extend(msg)
                while len(buf) >= 8:
                    obj, hdr = struct.unpack_from("=II", buf, 0); op, sz = hdr & 0xFFFF, hdr >> 16
                    if len(buf) < sz: break
                    body = bytes(buf[8:sz]); del buf[:sz]
                    if obj == 1 and op == 1:
                        (reg_id,) = struct.unpack("=I", body)
                        conn.sendall(_wm(reg_id, 0, struct.pack("=I", 1) + _ws("wl_output") + struct.pack("=I", 1))
                            + _wm(reg_id, 0, struct.pack("=I", 2) + _ws("wl_shm") + struct.pack("=I", 1))
                            + _wm(reg_id, 0, struct.pack("=I", 3) + _ws("zwlr_screencopy_manager_v1") + struct.pack("=I", 1)))
                    elif obj == 1 and op == 0:
                        (cb,) = struct.unpack("=I", body)
                        conn.sendall(_wm(cb, 0, struct.pack("=I", 0)) + _wm(1, 1, struct.pack("=I", cb)))
                    elif reg_id is not None and obj == reg_id and op == 0:
                        name, slen = struct.unpack_from("=II", body, 0)
                        (_, nid) = struct.unpack_from("=II", body, 8 + ((slen + 3) & ~3))
                        if name == 3: mgr_id = nid
                    elif mgr_id is not None and obj == mgr_id and op == 1:
                        f_id, _, _, _, _, fw, fh = struct.unpack("=IIiiiii", body)
                        conn.sendall(_wm(f_id, 0, struct.pack("=IIII", 1, fw, fh, fw * 4)))
                    elif f_id is not None and obj == f_id and op == 0:
                        conn.sendall(_wm(f_id, 2, struct.pack("=III", 0, 0, 0)))
threading.Thread(target=_serve_wl, daemon=True).start()

sd_st, cs_st = os.lstat(sdir), os.lstat(sdir / "control.sock")
sdir_id = (sd_st.st_dev, sd_st.st_ino)
os.write(ready_fd, json.dumps({{"v":1,"dir":str(sdir),"dir_dev":sd_st.st_dev,"dir_ino":sd_st.st_ino,
    "control_dev":cs_st.st_dev,"control_ino":cs_st.st_ino + (999 if mode == "mismatch_ino" else 0),
    "width":width,"height":height,"tablet":tablet,"xwayland":xwayland}}, separators=(",",":")).encode() + b"\n")
os.close(ready_fd)

ctrl.setblocking(False)
try:
    while not stop_evt.is_set():
        if (STATE / "exit_zero_now").exists():
            (STATE / "exit_zero_now").unlink(missing_ok=True); sys.exit(0)
        if not select.select([ctrl], [], [], 0.02)[0]: continue
        try: cli, _ = ctrl.accept()
        except OSError: continue
        with cli:
            raw = cli.recv(65536)
            if not raw: continue
            args = json.loads(raw.decode())
            with (STATE / "requests.log").open("a") as rf: rf.write(json.dumps(args) + "\n")
            if args == ["info"]:
                if mode == "stall_info": time.sleep(0.4); continue
                d = {{"backend":"sway","width":width,"height":height}}
                if tablet: d["tablet"] = True
                cli.sendall(b"+" + json.dumps(d).encode() + b"\n")
            elif args == ["focus"]:
                if (STATE / "hold_focus").exists():
                    (STATE / "focus_held").write_text("1")
                    while (STATE / "hold_focus").exists() and not stop_evt.is_set(): time.sleep(0.01)
                if (STATE / "focus_fail_once").exists():
                    (STATE / "focus_fail_once").unlink(missing_ok=True); cli.sendall(b"-Sway IPC timed out")
                else:
                    cli.sendall(b"+" + json.dumps({{"id":11,"pid":os.getpid(),"app_id":"fake","title":"LazyWin"}}).encode() + b"\n")
            elif args == ["windows"]:
                if (STATE / "rebind_on_windows").exists():
                    (STATE / "rebind_on_windows").unlink(missing_ok=True)
                    (sdir / "control.sock").unlink()
                    rw = socket.socket(socket.AF_UNIX); rw.bind(str(sdir / "control.sock")); rw.listen(1)
                wm = (STATE / "win_mode").read_text().strip() if (STATE / "win_mode").is_file() else "0"
                if wm == "timeout": time.sleep(0.25)
                elif wm == "bad": cli.sendall(b"+not-json")
                else: cli.sendall(b"+" + json.dumps({{"count": int(wm)}}).encode() + b"\n")
            elif args == ["screencopy"]:
                cli.sendall(b"+" + str(wl_p).encode())
            elif (STATE / "hold_key_ms").is_file() and args[0] == "key":
                ms = int((STATE / "hold_key_ms").read_text().strip()); (STATE / "hold_key_ms").unlink(missing_ok=True)
                (STATE / "key_in_flight").write_text("1"); time.sleep(ms / 1000.0); cli.sendall(b"+OK\n")
            else:
                if (STATE / "rebind_after_click").exists() and args[0] == "click":
                    (STATE / "rebind_after_click").unlink(missing_ok=True)
                    (sdir / "control.sock").unlink()
                    rep = socket.socket(socket.AF_UNIX); rep.bind(str(sdir / "control.sock")); rep.listen(2)
                    def _watch_rep():
                        rep.setblocking(False)
                        while not stop_evt.is_set():
                            if select.select([rep], [], [], 0.02)[0]:
                                c2, _ = rep.accept(); (STATE / "rep_traffic").write_bytes(c2.recv(4096)); c2.close()
                    threading.Thread(target=_watch_rep, daemon=True).start()
                cli.sendall(b"+OK\n")
finally:
    stop_evt.set(); ctrl.close(); wl.close()
    try:
        cur = os.lstat(sdir)
        if (cur.st_dev, cur.st_ino) == sdir_id: shutil.rmtree(sdir, ignore_errors=True)
    except OSError: pass
"#,
        state_str = state_dir.display()
    );
    let start_path = helper_dir.join("start");
    std::fs::write(&start_path, fake_start).unwrap();
    std::fs::set_permissions(&start_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let exe_display = helper_dir.join("cua").to_str().unwrap().to_owned();
    let make_cfg = |tablet: bool, timeout_ms: u64| {
        let mut c = LazyPrivateConfig::from_cli(Some("320x200"), false, tablet, None, None).unwrap();
        c.launcher_override = Some(vec![
            std::ffi::OsString::from("/usr/bin/python3"),
            std::ffi::OsString::from("-I"),
            std::ffi::OsString::from("-B"),
            start_path.as_os_str().to_owned(),
        ]);
        c.exe_display_override = Some(exe_display.clone());
        c.launch_timeout = std::time::Duration::from_millis(timeout_ms);
        c.shutdown_budget = std::time::Duration::from_secs(4);
        c
    };
    let count_spawns = || -> usize {
        std::fs::read_to_string(state_dir.join("spawns.log")).map(|s| s.lines().count()).unwrap_or(0)
    };

    // 1. Zero-idle invariants: unknown tool & pre-cancelled call spawn 0 helpers.
    let lazy1 = Arc::new(LazyPrivateBackend::new(make_cfg(true, 5000)));
    let srv1 = CuaServer::new_lazy(lazy1.clone(), SessionPolicy::resolve(&*lazy1), 320, false);
    assert!(
        srv1.tool_router.map.contains_key("pen_stroke")
            && !srv1.tool_router.map.contains_key("left_mouse_down")
    );
    assert!(call_lazy(&srv1, "unknown_tool", json!({})).await.is_err());
    assert_eq!(count_spawns(), 0);
    let (sp, _op) = tokio::io::duplex(64);
    let svcp = serve_directly(srv1.clone(), sp, None);
    let ctxp = RequestContext::new(NumberOrString::Number(1), svcp.peer().clone());
    ctxp.ct.cancel();
    assert!(srv1.call_tool(CallToolRequestParams::new("doctor".to_owned()), ctxp).await.is_err());
    assert_eq!(count_spawns(), 0);

    // 2. Mid-start cancel & dropped future roll back to Idle; concurrent first calls reuse 1 desktop.
    std::fs::write(state_dir.join("mode"), "hold_pre_ready").unwrap();
    std::fs::write(state_dir.join("pre_ready.hold"), "1").unwrap();
    let (sm, _om) = tokio::io::duplex(64);
    let svcm = serve_directly(srv1.clone(), sm, None);
    let ctxm = RequestContext::new(NumberOrString::Number(2), svcm.peer().clone());
    let ctm = ctxm.ct.clone();
    let srvm = srv1.clone();
    let mid =
        tokio::spawn(
            async move { srvm.call_tool(CallToolRequestParams::new("doctor".to_owned()), ctxm).await },
        );
    let dl = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !state_dir.join("pre_ready.reached").is_file() {
        assert!(std::time::Instant::now() < dl);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    ctm.cancel();
    assert!(mid.await.unwrap().unwrap_err().message.contains("cancelled"));
    while !state_dir.join("rolled_back.ok").is_file() {
        assert!(std::time::Instant::now() < dl);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let _ = std::fs::remove_file(state_dir.join("pre_ready.reached"));

    let mut drop_fut = Box::pin(call_lazy(&srv1, "get_focused", json!({})));
    loop {
        tokio::select! {
            _ = &mut drop_fut => panic!("expected hold"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {
                if state_dir.join("pre_ready.reached").is_file() { break; }
            }
        }
    }
    drop(drop_fut);
    std::fs::write(state_dir.join("mode"), "normal").unwrap();
    let _ = std::fs::remove_file(state_dir.join("pre_ready.hold"));

    let (r_doc, r_foc) =
        tokio::join!(call_lazy(&srv1, "doctor", json!({})), call_lazy(&srv1, "get_focused", json!({})));
    assert!(r_foc.unwrap().content[0].as_text().unwrap().text.contains("LazyWin"));
    assert_eq!(count_spawns(), 3);

    // 3. Doctor JSON (backend/tier/run_argv_prefix/control_argv_prefix) & POSIX-quoted empty-screen hint.
    let doc_v: Value = serde_json::from_str(&r_doc.unwrap().content[0].as_text().unwrap().text).unwrap();
    let sdir_str = std::fs::read_to_string(state_dir.join("last_sdir")).unwrap();
    assert_eq!(
        (doc_v["backend"].as_str(), doc_v["tier"].as_u64(), doc_v["private_lazy"].as_bool()),
        (Some("sway:lazy"), Some(1), Some(true))
    );
    assert!(doc_v.get("control_path").is_none());
    assert_eq!(doc_v["run_argv_prefix"], json!([exe_display, "private", "run", sdir_str, "--"]));
    assert_eq!(doc_v["control_argv_prefix"], json!([exe_display, "private", "control", sdir_str]));

    std::fs::write(state_dir.join("win_mode"), "0").unwrap();
    let shot0 = call_lazy(&srv1, "screenshot", json!({})).await.unwrap();
    assert_eq!(shot0.content.len(), 2);
    assert_eq!(
        shot0.content[1].as_text().unwrap().text,
        format!(
            "No app windows yet. Run {} 'private' 'run' {} '--' PROGRAM in a shell on this host, then take another screenshot.",
            posix_shell_quote(&exe_display),
            posix_shell_quote(&sdir_str),
        )
    );
    for wm in ["1", "bad", "timeout"] {
        std::fs::write(state_dir.join("win_mode"), wm).unwrap();
        assert_eq!(call_lazy(&srv1, "screenshot", json!({})).await.unwrap().content.len(), 1);
    }

    // 4. Transient doctor focus failure omits prefixes WITHOUT killing healthy session.
    std::fs::write(state_dir.join("focus_fail_once"), "1").unwrap();
    let doc_t: Value = serde_json::from_str(
        &call_lazy(&srv1, "doctor", json!({})).await.unwrap().content[0].as_text().unwrap().text,
    )
    .unwrap();
    assert!(
        doc_t["daemon"].is_null()
            && doc_t.get("run_argv_prefix").is_none()
            && doc_t.get("control_argv_prefix").is_none()
    );
    assert!(call_lazy(&srv1, "screenshot", json!({})).await.is_ok());
    assert_eq!(count_spawns(), 3);

    // 5. Mid-batch socket replacement: zero replacement traffic, scrubs batch, sticky Failed.
    std::fs::write(state_dir.join("rebind_after_click"), "1").unwrap();
    let batch_rep = call_lazy(
        &srv1,
        "computer_batch",
        json!({"actions":[{"action":"click","x":10,"y":10},{"action":"click","x":20,"y":20}]}),
    )
    .await
    .unwrap();
    assert_eq!(batch_rep.is_error, Some(true));
    assert!(batch_rep.content.last().unwrap().as_text().unwrap().text.contains("Private desktop replaced."));
    assert!(!state_dir.join("rep_traffic").exists());
    let fdoc: Value = serde_json::from_str(
        &call_lazy(&srv1, "doctor", json!({})).await.unwrap().content[0].as_text().unwrap().text,
    )
    .unwrap();
    assert!(fdoc["daemon"].is_null() && fdoc.get("run_argv_prefix").is_none());
    assert_eq!(count_spawns(), 3);
    lazy1.finish_shutdown().await.unwrap();
    lazy1.finish_shutdown().await.unwrap();

    // 6. Startup fault matrix + unexpected exit 0 + post-capture rebind suppress stale image.
    for (fault, t_ms) in [
        ("exit_before_ready", 3000),
        ("bad_ready_json", 3000),
        ("oversized_ready", 3000),
        ("mismatch_ino", 3000),
        ("stall_info", 180),
    ] {
        std::fs::write(state_dir.join("mode"), fault).unwrap();
        let before = count_spawns();
        let lz = Arc::new(LazyPrivateBackend::new(make_cfg(false, t_ms)));
        let sv = CuaServer::new_lazy(lz.clone(), SessionPolicy::resolve(&*lz), 320, false);
        assert!(call_lazy(&sv, "screenshot", json!({})).await.is_err());
        let dj: Value = serde_json::from_str(
            &call_lazy(&sv, "doctor", json!({})).await.unwrap().content[0].as_text().unwrap().text,
        )
        .unwrap();
        assert_eq!(count_spawns(), before + 1);
        assert!(dj["daemon"].is_null() && dj.get("run_argv_prefix").is_none());
        lz.finish_shutdown().await.unwrap();
    }

    std::fs::write(state_dir.join("mode"), "normal").unwrap();
    let lz_ex = Arc::new(LazyPrivateBackend::new(make_cfg(false, 5000)));
    let sv_ex = CuaServer::new_lazy(lz_ex.clone(), SessionPolicy::resolve(&*lz_ex), 320, false);
    call_lazy(&sv_ex, "get_focused", json!({})).await.unwrap();
    let before_ex = count_spawns();
    std::fs::write(state_dir.join("exit_zero_now"), "1").unwrap();
    let w_dead = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while call_lazy(&sv_ex, "get_focused", json!({})).await.is_ok() {
        assert!(std::time::Instant::now() < w_dead);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(count_spawns(), before_ex);
    lz_ex.finish_shutdown().await.unwrap();

    let lz_w = Arc::new(LazyPrivateBackend::new(make_cfg(false, 5000)));
    let sv_w = CuaServer::new_lazy(lz_w.clone(), SessionPolicy::resolve(&*lz_w), 320, false);
    call_lazy(&sv_w, "get_focused", json!({})).await.unwrap();
    std::fs::write(state_dir.join("rebind_on_windows"), "1").unwrap();
    let stale_err = call_lazy(&sv_w, "screenshot", json!({})).await.unwrap_err();
    assert!(stale_err.message.contains("Private desktop replaced."));
    lz_w.finish_shutdown().await.unwrap();

    // 7. Queued-input EOF refuses Call 2 and delivers ZERO downstream key input;
    // late handler past drain_budget fails closed with incomplete output error.
    let _ = std::fs::remove_file(state_dir.join("requests.log"));
    std::fs::write(state_dir.join("win_mode"), "1").unwrap();
    let lz_q = Arc::new(LazyPrivateBackend::new(make_cfg(false, 5000)));
    let sv_q = CuaServer::new_lazy(lz_q.clone(), SessionPolicy::resolve(&*lz_q), 320, false);
    let shut_q = sv_q.shutdown_signaled.clone();
    let (mut cw, sr) = tokio::io::duplex(8192);
    let (sw, mut cr) = tokio::io::duplex(65536);
    let srv_q = tokio::spawn(async move {
        crate::mcp::stdio::serve_stdio_lazy_with_server(sv_q, sr, sw, std::time::Duration::from_secs(2)).await
    });
    let mut cr_lines = tokio::io::BufReader::new(&mut cr);
    async fn read_line_json(r: &mut tokio::io::BufReader<&mut tokio::io::DuplexStream>) -> Value {
        let mut s = String::new();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), r.read_line(&mut s))
                .await
                .unwrap()
                .unwrap()
                > 0
        );
        serde_json::from_str(&s).unwrap()
    }
    cw.write_all(concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"q\",\"version\":\"1\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"screenshot\",\"arguments\":{}}}\n",
    ).as_bytes()).await.unwrap();
    assert_eq!(read_line_json(&mut cr_lines).await["id"], 1);
    assert_eq!(read_line_json(&mut cr_lines).await["id"], 2);
    let _ = std::fs::remove_file(state_dir.join("requests.log"));

    std::fs::write(state_dir.join("hold_focus"), "1").unwrap();
    cw.write_all(concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"get_focused\",\"arguments\":{}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{\"name\":\"press_key\",\"arguments\":{\"key\":\"Return\"}}}\n",
    ).as_bytes()).await.unwrap();
    let wh = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !state_dir.join("focus_held").is_file() {
        assert!(std::time::Instant::now() < wh);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    drop(cw);
    let we = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !shut_q.load(std::sync::atomic::Ordering::Acquire) {
        assert!(std::time::Instant::now() < we);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let _ = std::fs::remove_file(state_dir.join("hold_focus"));
    let r1 = read_line_json(&mut cr_lines).await;
    let r2 = read_line_json(&mut cr_lines).await;
    let resp5 = if r1["id"] == 5 { r1 } else { r2 };
    assert!(resp5.get("error").is_some(), "queued Call 2 after EOF must error: {resp5}");
    tokio::time::timeout(std::time::Duration::from_secs(4), srv_q).await.unwrap().unwrap().unwrap();
    assert!(!std::fs::read_to_string(state_dir.join("requests.log")).unwrap_or_default().contains("\"key\""));

    // Late blocking handler past drain_budget (100 ms) fails closed.
    let _ = std::fs::remove_file(state_dir.join("key_in_flight"));
    std::fs::write(state_dir.join("hold_key_ms"), "400").unwrap();
    let lz_l = Arc::new(LazyPrivateBackend::new(make_cfg(false, 5000)));
    let sv_l = CuaServer::new_lazy(lz_l.clone(), SessionPolicy::resolve(&*lz_l), 320, false);
    let (mut cwl, srl) = tokio::io::duplex(8192);
    let (swl, mut crl) = tokio::io::duplex(65536);
    let srv_l = tokio::spawn(async move {
        crate::mcp::stdio::serve_stdio_lazy_with_server(sv_l, srl, swl, std::time::Duration::from_millis(100))
            .await
    });
    let mut crl_lines = tokio::io::BufReader::new(&mut crl);
    cwl.write_all(concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"l\",\"version\":\"1\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"screenshot\",\"arguments\":{}}}\n",
    ).as_bytes()).await.unwrap();
    assert_eq!(read_line_json(&mut crl_lines).await["id"], 1);
    assert_eq!(read_line_json(&mut crl_lines).await["id"], 2);
    cwl.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"press_key\",\"arguments\":{\"key\":\"Return\"}}}\n").await.unwrap();
    let wk = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !state_dir.join("key_in_flight").is_file() {
        assert!(std::time::Instant::now() < wk);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    drop(cwl);
    let late_err = tokio::time::timeout(std::time::Duration::from_secs(3), srv_l)
        .await
        .unwrap()
        .unwrap()
        .expect_err("late handler past drain_budget must fail");
    assert!(late_err.to_string().contains("incomplete output"), "{late_err:#}");
}
