use super::*;
use crate::mcp::tests::{focused, params, SIDE};
use rmcp::{
    model::{CallToolRequestParams, NumberOrString},
    service::{serve_directly, RequestContext},
};
use serde_json::{json, Value};

async fn call(server: &CuaServer, name: &str, args: Value) -> Result<CallToolResult, ErrorData> {
    let (stream, _other) = tokio::io::duplex(64);
    let service = serve_directly(server.clone(), stream, None);
    let ctx = RequestContext::new(NumberOrString::Number(1), service.peer().clone());
    let request = CallToolRequestParams::new(name.to_owned())
        .with_arguments(args.as_object().unwrap().clone());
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
    assert!(matches!(desktop.take().as_slice(), [
        Request::Screenshot { region: None, .. }, Request::PointerMove { x: 1, y: 2 }
    ]));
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
    let result = call(&server, "computer_batch", json!({"actions":actions}))
        .await
        .unwrap();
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
        for old in [
            "left_click",
            "double_click",
            "mouse_move",
            "left_click_drag",
            "type",
            "key",
        ] {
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
            assert!(tools.get(name).unwrap().input_schema["properties"]
                .get(field)
                .is_some());
        }
        let enabled = pen;
        let schema =
            serde_json::to_string(tools.get("computer_batch").unwrap().input_schema.as_ref())
                .unwrap();
        assert!(schema.contains("\"press_key\""));
        for name in ["pen_click", "pen_stroke"] {
            assert_eq!(tools.has_route(name), enabled);
            assert_eq!(schema.contains(&format!("\"{name}\"")), enabled);
        }
        if !enabled {
            assert!(call(&server, "pen_click", json!({"x":1, "y":1}))
                .await
                .is_err());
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
        let batch = call(&server, "computer_batch", json!({"actions":[args]}))
            .await
            .unwrap();
        assert_eq!(batch.is_error, Some(true), "{tool}");
    }
    assert!(desktop.take().is_empty());
}

#[tokio::test]
async fn invalid_coordinates_counts_and_ticks_never_reach_the_desktop() {
    let (server, desktop) = focused(true).await;
    let fresh = CuaServer::new(desktop.clone(), 80);
    let err = call(&fresh, "click", json!({"x":1, "y":1}))
        .await
        .unwrap_err();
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
        let err = call(&server, tool, args.clone())
            .await
            .expect_err(&format!("should reject {tool} {args}"));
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
    assert!(matches!(
        desktop.take().as_slice(),
        [Request::Click {
            button: Button::Left,
            count: 1,
            ..
        }]
    ));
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
    assert_eq!(
        result
            .content
            .iter()
            .filter(|c| c.as_image().is_some())
            .count(),
        4
    );
    let calls = desktop.take();
    let Request::Screenshot { region, .. } = calls[1] else {
        panic!("expected a zoom")
    };
    assert_eq!(
        region,
        Some(Rect {
            x: 396,
            y: 84,
            width: 20,
            height: 36
        })
    );
    assert!(matches!(calls[2], Request::Click { x: 412, y: 116, .. }));
    let n = calls.len();
    assert!(matches!(
        calls[n - 3],
        Request::Screenshot {
            region: Some(SIDE),
            cursor: Some(true),
            max_side: Some(40),
            ..
        }
    ));
    assert!(matches!(
        calls[n - 2],
        Request::PointerMove { x: 412, y: 116 }
    ));
}

#[tokio::test]
async fn direct_and_batched_strokes_share_view_and_style_after_zoom() {
    let (server, desktop) = focused(true).await;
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
        .sky_batch(params(json!({"actions":[args]})))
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
    let (server, desktop) = focused(true).await;
    for points in [
        json!([]),
        json!([[2, 3], [80, 0]]),
        json!([[2, 3], [0, 48]]),
    ] {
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
    let result = server
        .sky_pen_click(params(json!({"x":5,"y":6, "settle":true})))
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
