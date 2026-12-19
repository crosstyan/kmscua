//! Translate Skydive geometry into the overlay's flat, video-coordinate objects.
//! The receiver validates the geometry against the current video dimensions.
use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, InkGesture, InkTool};
use serde_json::{Value, json};

fn with_id(mut shape: Value, id: Option<&str>) -> Option<Value> {
    if let Some(id) = id {
        if !(1..=256).contains(&id.encode_utf16().count()) {
            return None;
        }
        shape["id"] = json!(id);
    }
    Some(shape)
}

pub(super) fn label(text: &str, at: Option<CommandPoint>, id: Option<&str>) -> Option<Value> {
    if text.trim().is_empty() {
        return None;
    }
    let text: String = text.chars().take(1024).collect();
    let mut shape = json!({"type":"label", "text":text});
    if let Some(p) = at {
        shape["x"] = json!(p.x);
        shape["y"] = json!(p.y);
    }
    with_id(shape, id)
}

fn dimensions(size: &Value) -> Option<(f64, f64)> {
    if let Some(side) = size.as_f64() {
        return Some((side, side));
    }
    if let Some([w, h]) = size.as_array().map(Vec::as_slice) {
        return Some((w.as_f64()?, h.as_f64()?));
    }
    for (w, h) in [("width", "height"), ("w", "h"), ("x", "y")] {
        if let (Some(w), Some(h)) = (size[w].as_f64(), size[h].as_f64()) {
            return Some((w, h));
        }
    }
    None
}

fn ink(points: &[CommandPoint]) -> Option<Value> {
    if !(2..=512).contains(&points.len()) {
        return None;
    }
    let points: Vec<_> = points.iter().map(|p| [p.x, p.y]).collect();
    Some(json!({"type":"ink","points":points}))
}

pub(super) fn shape(cmd: &CommandBody) -> Option<Value> {
    use CommandKind::*;
    let id = cmd.drawing_id.as_deref();
    let xy = cmd.x.zip(cmd.y).map(|(x, y)| CommandPoint { x, y });
    let at = cmd.at.or(cmd.origin).or(xy);
    let shape = match &cmd.kind {
        ClearAnnotations => return with_id(json!({"type":"clear"}), id),
        // The hosted service also sends the short DSL spelling as JSON.
        // It clears annotations only, never application or terminal input.
        Other(name) if matches!(name.as_str(), "computer.clear" | "clear") => {
            return with_id(json!({"type":"clear"}), id);
        }
        Label | Platter | Stop | Hangup | TaskFinish => {
            let text = cmd
                .text
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or(cmd.title.as_deref())?;
            return label(text, at, id);
        }
        Box | Rect | Fill => {
            let CommandPoint { mut x, mut y } = cmd.origin.or(cmd.from).or(at)?;
            let (width, height) = if let Some(to) = cmd.to {
                let size = ((to.x - x).abs(), (to.y - y).abs());
                x = x.min(to.x);
                y = y.min(to.y);
                size
            } else {
                dimensions(cmd.size.as_ref()?)?
            };
            if !(width.is_finite() && height.is_finite() && width > 0. && height > 0.) {
                return None;
            }
            json!({"type":"rect","x":x,"y":y,"width":width,"height":height})
        }
        Line => {
            let start = cmd.from.or(at)?;
            let end = cmd.to?;
            json!({"type":"arrow","x":start.x,"y":start.y,"end_x":end.x,"end_y":end.y})
        }
        Circle => {
            let center = cmd.center.or(at)?;
            let radius = cmd.radius.filter(|r| r.is_finite() && *r > 0.)?;
            let points: Vec<_> = (0..=32)
                .map(|i| {
                    let (sin, cos) = (std::f64::consts::TAU * f64::from(i % 32) / 32.).sin_cos();
                    [center.x + radius * cos, center.y + radius * sin]
                })
                .collect();
            json!({"type":"ink","points":points})
        }
        Polyline => ink(cmd.points.as_deref()?)?,
        Ink => {
            let stroke = cmd.ink.as_ref()?;
            if !matches!(stroke.gesture, InkGesture::Stroke | InkGesture::Down) {
                return None;
            }
            match stroke.tool {
                InkTool::Text1 => {
                    return label(stroke.text.as_deref()?, Some(*stroke.points.first()?), id);
                }
                InkTool::Bg | InkTool::Selection | InkTool::Eraser => return None,
                _ => ink(&stroke.points)?,
            }
        }
        _ => return None,
    };
    with_id(shape, id)
}
