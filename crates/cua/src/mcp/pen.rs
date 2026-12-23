//! Agent-facing stylus arguments. Compact tuples cover the common case.
//! Named samples also allow individual tilt axes to be overridden.

use super::*;
use kmscua_proto::{validate_stroke, PenPoint};

#[derive(Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum PenPointParam {
    XY([i32; 2]),
    Pressure((i32, i32, f32)),
    Named {
        x: i32,
        y: i32,
        pressure: Option<f32>,
        tilt_x: Option<i32>,
        tilt_y: Option<i32>,
    },
}

#[derive(Deserialize, JsonSchema, Default)]
pub struct PenStyle {
    /// Default pressure (0.5).
    #[schemars(range(min = 0, max = 1))]
    pressure: Option<f32>,
    /// Default horizontal tilt (0).
    #[schemars(range(min = -64, max = 63))]
    tilt_x: Option<i32>,
    /// Default vertical tilt (0).
    #[schemars(range(min = -64, max = 63))]
    tilt_y: Option<i32>,
    /// Flip to the stylus eraser.
    eraser: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PenClickParams {
    pub coordinate: [i32; 2],
    #[serde(flatten)]
    pub style: PenStyle,
    /// Modifier keys, e.g. "alt".
    pub text: Option<String>,
    pub settle: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PenStrokeParams {
    /// [x,y], [x,y,pressure], or {x,y,pressure?,tilt_x?,tilt_y?}. Samples override stroke defaults.
    #[schemars(length(min = 1, max = 1024))]
    pub points: Vec<PenPointParam>,
    #[serde(flatten)]
    pub style: PenStyle,
    /// Curve through the points. Default straight segments.
    pub smooth: Option<bool>,
    /// Travel time in seconds. Default follows path length.
    #[schemars(range(min = 0.01, max = 10))]
    pub duration: Option<f32>,
    /// Modifier keys held for the gesture.
    pub text: Option<String>,
    pub settle: Option<bool>,
}

impl PenStyle {
    fn point(&self, sample: &PenPointParam, view: View) -> Result<PenPoint, ErrorData> {
        let (x, y, pressure, tilt_x, tilt_y) = match *sample {
            PenPointParam::XY([x, y]) => (x, y, None, None, None),
            PenPointParam::Pressure((x, y, p)) => (x, y, Some(p), None, None),
            PenPointParam::Named {
                x,
                y,
                pressure,
                tilt_x,
                tilt_y,
            } => (x, y, pressure, tilt_x, tilt_y),
        };
        view.check(x, y)?;
        let (x, y) = view.to_scanout(x, y);
        Ok(PenPoint {
            x,
            y,
            pressure: pressure.or(self.pressure).unwrap_or(0.5),
            tilt_x: tilt_x.or(self.tilt_x).unwrap_or(0),
            tilt_y: tilt_y.or(self.tilt_y).unwrap_or(0),
        })
    }
}

impl CuaServer {
    pub(super) async fn do_pen_click(
        &self,
        coord: [i32; 2],
        style: &PenStyle,
        text: &Option<String>,
    ) -> Result<(), ErrorData> {
        let p = style.point(&PenPointParam::XY(coord), *self.view.lock().unwrap())?;
        p.validate().map_err(|e| bad(e.to_string()))?;
        let req = Request::PenClick {
            x: p.x,
            y: p.y,
            pressure: p.pressure,
            tilt_x: p.tilt_x,
            tilt_y: p.tilt_y,
            eraser: style.eraser.unwrap_or(false),
            modifiers: modifiers(text),
        };
        self.blocking(move |c| c.call(&req)).await.map(drop)
    }

    pub(super) async fn do_pen_stroke(
        &self,
        samples: &[PenPointParam],
        style: &PenStyle,
        smooth: Option<bool>,
        duration: Option<f32>,
        text: &Option<String>,
    ) -> Result<(), ErrorData> {
        // A concurrent screenshot must never change scale halfway through a stroke.
        let view = *self.view.lock().unwrap();
        let points = samples
            .iter()
            .enumerate()
            .map(|(i, p)| {
                style
                    .point(p, view)
                    .map_err(|e| bad(format!("points[{i}]: {}", e.message)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        validate_stroke(&points, duration).map_err(|e| bad(format!("{e:#}")))?;
        let req = Request::PenStroke {
            points,
            smooth: smooth.unwrap_or(false),
            duration,
            eraser: style.eraser.unwrap_or(false),
            modifiers: modifiers(text),
        };
        self.blocking(move |c| c.call(&req)).await.map(drop)
    }
}
