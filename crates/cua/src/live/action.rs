//! Translate one model proposal against the exact image the planner received.
//! Confirmation text describes the resulting input, never the model's summary.

use anyhow::{bail, ensure, Context, Result};
use kmscua_proto::{Button, Request, ScreenshotInfo};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Action {
    pub(super) kind: String,
    x: Option<f64>,
    y: Option<f64>,
    end_x: Option<f64>,
    end_y: Option<f64>,
    #[serde(default)]
    delta_x: f64,
    #[serde(default)]
    delta_y: f64,
    #[serde(default)]
    mouse_button: String,
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    display_id: String,
    #[serde(default)]
    target_window_id: String,
    #[serde(default, rename = "summary")]
    _summary: String,
}

#[derive(Debug)]
pub(super) enum Prepared {
    Input(Request),
    Text(String),
}

impl Action {
    pub(super) fn prepare(&self, info: &ScreenshotInfo) -> Result<Prepared> {
        ensure!(
            self.display_id.is_empty() && self.target_window_id.is_empty(),
            "cannot verify a planner-specified display or window"
        );
        let point = |x: Option<f64>, y: Option<f64>| -> Result<(i32, i32)> {
            let (x, y) = x.zip(y).context("missing pointer coordinates")?;
            let scale = f64::from(info.scale);
            ensure!(scale.is_finite() && scale > 0.0, "invalid screenshot scale");
            let axis = |value: f64, size: u32, source: u32, origin: i32| -> Result<i32> {
                ensure!(
                    (0.0..f64::from(size)).contains(&value),
                    "point outside screenshot"
                );
                // The shorter axis can differ by one pixel after resizing.
                let offset = (value * f64::from(source) / f64::from(size)).round();
                // A fractional coordinate near the edge can round into the next display.
                ensure!(
                    (0.0..f64::from(source)).contains(&offset),
                    "point outside source region"
                );
                i32::try_from(i64::from(origin) + offset as i64)
                    .context("desktop coordinate overflow")
            };
            Ok((
                axis(x, info.width, info.source_width, info.origin_x)?,
                axis(y, info.height, info.source_height, info.origin_y)?,
            ))
        };
        let button = || match (self.kind.as_str(), self.mouse_button.as_str()) {
            ("right_click", "" | "right") => Ok(Button::Right),
            ("right_click", _) => bail!("conflicting right-click button"),
            (_, "" | "left") => Ok(Button::Left),
            (_, "middle") => Ok(Button::Middle),
            (_, "right") => Ok(Button::Right),
            _ => bail!("unsupported mouse button"),
        };
        let req = match self.kind.as_str() {
            "move" => {
                let (x, y) = point(self.x, self.y)?;
                Request::PointerMove { x, y }
            }
            "click" | "double_click" | "right_click" => {
                let (x, y) = point(self.x, self.y)?;
                let count = if self.kind == "double_click" { 2 } else { 1 };
                Request::Click {
                    x,
                    y,
                    button: button()?,
                    count,
                    modifiers: vec![],
                }
            }
            "drag" => {
                let (from_x, from_y) = point(self.x, self.y)?;
                let (to_x, to_y) = point(self.end_x, self.end_y)?;
                // cuad interpolates the drag in signed desktop coordinates.
                let steps = 16;
                for (from, to) in [(from_x, to_x), (from_y, to_y)] {
                    to.checked_sub(from)
                        .and_then(|d| d.checked_mul(steps))
                        .context("drag exceeds desktop coordinate range")?;
                }
                Request::Drag {
                    from_x,
                    from_y,
                    to_x,
                    to_y,
                    button: button()?,
                    steps: steps as u32,
                    modifiers: vec![],
                }
            }
            "scroll" => {
                let (x, y) = point(self.x, self.y)?;
                let detents = |v: f64| -> Result<i32> {
                    ensure!(
                        v.fract() == 0.0 && v.abs() <= 50.0,
                        "expected up to 50 whole wheel detents"
                    );
                    Ok(v as i32)
                };
                let (dx, dy) = (detents(self.delta_x)?, detents(self.delta_y)?);
                ensure!(dx != 0 || dy != 0, "empty scroll");
                Request::Scroll {
                    x,
                    y,
                    dx,
                    dy,
                    modifiers: vec![],
                }
            }
            "text" => {
                ensure!(
                    (1..=256).contains(&self.text.chars().count()),
                    "expected 1–256 characters"
                );
                ensure!(
                    self.text
                        .chars()
                        .all(|c| !c.is_control() || matches!(c, '\n' | '\t')),
                    "unsupported control character in text"
                );
                return Ok(Prepared::Text(self.text.clone()));
            }
            "press" | "hotkey" => {
                let count = if self.kind == "press" { 1..=1 } else { 2..=8 };
                ensure!(
                    count.contains(&self.keys.len()),
                    "expected one key for press or 2–8 keys for hotkey"
                );
                for key in &self.keys {
                    // cuad also splits each string on '+'. Keep the bound on actual keys.
                    ensure!(
                        (1..=32).contains(&key.len())
                            && key.bytes().all(|b| b.is_ascii_graphic() && b != b'+'),
                        "expected individual key names"
                    );
                }
                Request::KeyCombo {
                    keys: self.keys.clone(),
                }
            }
            _ => bail!("unsupported planner action"),
        };
        Ok(Prepared::Input(req))
    }
}

impl Prepared {
    /// For local confirmation only. Includes the exact text that will be typed.
    pub(super) fn summary(&self) -> String {
        match self {
            Self::Text(text) => format!("type {text:?}"),
            Self::Input(req) => match req {
                Request::PointerMove { x, y } => format!("move to ({x}, {y})"),
                Request::Click {
                    x,
                    y,
                    button,
                    count,
                    ..
                } => format!("{button:?} click ×{count} at ({x}, {y})"),
                Request::Drag {
                    from_x,
                    from_y,
                    to_x,
                    to_y,
                    button,
                    ..
                } => {
                    format!("{button:?} drag from ({from_x}, {from_y}) to ({to_x}, {to_y})")
                }
                Request::Scroll { x, y, dx, dy, .. } => {
                    format!("scroll dx={dx} dy={dy} at ({x}, {y})")
                }
                Request::KeyCombo { keys } => format!("press {}", keys.join("+")),
                _ => unreachable!("only complete gestures can be prepared"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn view() -> ScreenshotInfo {
        ScreenshotInfo {
            width: 200,
            height: 100,
            source_width: 300,
            source_height: 150,
            origin_x: -300,
            origin_y: 30,
            scale: 1.5,
            mime: "image/jpeg".into(),
            cursor: None,
            grab_ms: 0.0,
            encode_ms: 0.0,
        }
    }

    fn prepare(v: Value) -> Result<Prepared> {
        serde_json::from_value::<Action>(v)?.prepare(&view())
    }

    #[test]
    fn binds_both_endpoints_to_the_observed_crop() {
        let drag = prepare(json!({"kind":"drag","x":0,"y":1,"end_x":199,"end_y":99})).unwrap();
        assert!(matches!(
            drag,
            Prepared::Input(Request::Drag {
                from_x: -300,
                from_y: 32,
                to_x: -1,
                to_y: 179,
                button: Button::Left,
                ..
            })
        ));
        let click =
            prepare(json!({"kind":"right_click","x":12.5,"y":50,"summary":"just moving"})).unwrap();
        assert_eq!(click.summary(), "Right click ×1 at (-281, 105)");
        let wheel = prepare(json!({"kind":"scroll","x":1,"y":2,"delta_x":-2,"delta_y":4})).unwrap();
        assert!(matches!(
            wheel,
            Prepared::Input(Request::Scroll { dx: -2, dy: 4, .. })
        ));
    }

    #[test]
    fn rejects_incomplete_unsafe_or_unsupported_gestures() {
        for v in [
            json!({"kind":"click","x":0}),
            json!({"kind":"click","x":-1,"y":1}),
            json!({"kind":"move","x":200,"y":2}),
            json!({"kind":"move","x":199.9,"y":0}),
            json!({"kind":"drag","x":1,"y":2,"end_x":3}),
            json!({"kind":"drag","x":1,"y":2,"end_x":3,"end_y":100}),
            json!({"kind":"right_click","x":0,"y":2,"mouse_button":"left"}),
            json!({"kind":"scroll","x":0,"y":2,"delta_y":0.5}),
            json!({"kind":"scroll","x":0,"y":2,"delta_y":51}),
            json!({"kind":"press","keys":["ctrl+s"]}),
            json!({"kind":"hotkey","keys":vec!["a";9]}),
            json!({"kind":"text","text":"abc\u{1b}"}),
            json!({"kind":"text","text":"a".repeat(257)}),
            json!({"kind":"press","keys":["a"],"target_window_id":"x"}),
            json!({"kind":"focus_window"}),
            json!({"kind":"release"}),
        ] {
            assert!(prepare(v).is_err());
        }
    }

    #[test]
    fn rejects_bad_geometry_before_dispatch() {
        let mut action: Action =
            serde_json::from_value(json!({"kind":"move","x":2,"y":0})).unwrap();
        let mut info = view();
        info.origin_x = i32::MAX;
        assert!(action.prepare(&info).is_err());
        info.origin_x = 0;
        info.scale = f32::NAN;
        assert!(action.prepare(&info).is_err());
        action.y = Some(f64::INFINITY);
        assert!(action.prepare(&view()).is_err());
    }

    #[test]
    fn escapes_text_for_local_confirmation() {
        let text = prepare(json!({"kind":"text","text":"café\n\t\"yes\""})).unwrap();
        assert_eq!(text.summary(), r#"type "café\n\t\"yes\"""#);
        let chord = prepare(json!({"kind":"hotkey","keys":["ctrl","s"]})).unwrap();
        assert_eq!(chord.summary(), "press ctrl+s");
    }
}
