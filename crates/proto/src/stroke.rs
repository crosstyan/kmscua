//! Timed tablet frames shared by the physical and private input backends.
use super::{validate_stroke, PenPoint};
use anyhow::Result;
use std::time::Duration;

// Use a monotone cubic per axis so smooth strokes pass through all anchors
// and never swing outside their bounding box, even on sharp reversals.
fn axis(prev: i32, a: i32, b: i32, next: i32, t: f64, smooth: bool) -> i32 {
    let (a, b) = (f64::from(a), f64::from(b));
    let d = b - a;
    let slope = |other: f64| {
        if other * d <= 0.0 {
            0.0
        } else {
            2.0 * d * other / (d + other)
        }
    };
    let value = if smooth {
        let s = 1.0 - t;
        a + d * t * t * (3.0 - 2.0 * t)
            + t * s * (s * slope(a - f64::from(prev)) - t * slope(f64::from(next) - b))
    } else {
        a + d * t
    };
    value.round() as i32
}

/// Validate the stroke and generate the same timed frames for both the
/// private compositor and uinput. The first point is the initial tip-down.
/// At most one extra frame per segment is needed beyond 125 Hz for 10 s.
pub fn sample_stroke(
    points: &[PenPoint],
    smooth: bool,
    duration: Option<f32>,
) -> Result<Vec<(Duration, PenPoint)>> {
    validate_stroke(points, duration)?;
    let mut frames = Vec::with_capacity(points.len());
    frames.push((Duration::ZERO, points[0]));
    // Reserve travel time for pressure-only changes at a stationary tip.
    let length = |pair: &[PenPoint]| {
        let [a, b] = [pair[0], pair[1]];
        f64::from(a.x.abs_diff(b.x))
            .hypot(f64::from(a.y.abs_diff(b.y)))
            .max(12.0)
    };
    let total: f64 = points.windows(2).map(length).sum();
    let seconds = duration
        .map(f64::from)
        .unwrap_or_else(|| (total / 1500.0).clamp(0.04, 10.0));
    let mut traveled = 0.0;
    for (i, pair) in points.windows(2).enumerate() {
        let (a, b) = (pair[0], pair[1]);
        let prev = points[i.saturating_sub(1)];
        let next = points.get(i + 2).copied().unwrap_or(b);
        let dist = length(pair);
        // About 125 Hz, always including the exact endpoint of each segment.
        let steps = (seconds * dist / total * 125.0).ceil() as u32;
        for j in 1..=steps {
            let t = f64::from(j) / f64::from(steps);
            let at = Duration::from_secs_f64(seconds * (traveled + dist * t) / total);
            let p = if j == steps {
                b
            } else {
                PenPoint {
                    x: axis(prev.x, a.x, b.x, next.x, t, smooth),
                    y: axis(prev.y, a.y, b.y, next.y, t, smooth),
                    pressure: a.pressure + (b.pressure - a.pressure) * t as f32,
                    tilt_x: axis(0, a.tilt_x, b.tilt_x, 0, t, false),
                    tilt_y: axis(0, a.tilt_y, b.tilt_y, 0, t, false),
                }
            };
            frames.push((at, p));
        }
        traveled += dist;
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: PenPoint = PenPoint {
        x: 0,
        y: 0,
        pressure: 0.0,
        tilt_x: -60,
        tilt_y: 60,
    };

    #[test]
    fn smooth_path_hits_anchors_without_overshoot_or_timing_drift() {
        // Two segments with a 1:2 length ratio and a sharp y reversal.
        let peak = PenPoint {
            x: 60,
            y: 80,
            ..START
        };
        let end = PenPoint {
            x: 180,
            y: -80,
            ..START
        };
        let mut last = Duration::ZERO;
        let mut curved = false;
        let mut anchors = Vec::new();
        for &(at, p) in &sample_stroke(&[START, peak, end], true, Some(0.75)).unwrap()[1..] {
            assert!(at > last);
            last = at;
            if at <= Duration::from_millis(250) {
                assert!((0..=60).contains(&p.x) && (0..=80).contains(&p.y));
                curved |= (4 * p.x - 3 * p.y).abs() > 4;
            } else {
                assert!((60..=180).contains(&p.x) && (-80..=80).contains(&p.y));
            }
            if at == Duration::from_millis(250) || at == Duration::from_millis(750) {
                anchors.push(p);
            }
        }
        assert!(curved);
        assert_eq!(anchors, [peak, end]);
        assert_eq!(last, Duration::from_millis(750));
    }

    #[test]
    fn stationary_tip_interpolates_pressure_and_tilt() {
        let end = PenPoint {
            pressure: 1.0,
            tilt_x: 60,
            tilt_y: -60,
            ..START
        };
        let frames: Vec<_> = sample_stroke(&[START, end], true, Some(0.125))
            .unwrap()
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        assert!(frames.contains(&PenPoint {
            pressure: 0.5,
            tilt_x: 0,
            tilt_y: 0,
            ..START
        }));
        assert_eq!(frames.last(), Some(&end));
    }

    #[test]
    fn automatic_duration_is_bounded_for_dense_strokes() {
        let points: Vec<_> = (0..crate::MAX_PEN_POINTS)
            .map(|i| PenPoint {
                x: if i % 2 == 0 { 0 } else { 3840 },
                ..START
            })
            .collect();
        let mut last = Duration::ZERO;
        let frames = sample_stroke(&points, false, None).unwrap();
        assert!(frames.len() <= 2300);
        assert_eq!(frames[0], (Duration::ZERO, points[0]));
        for &(at, _) in &frames[1..] {
            assert!(at > last);
            last = at;
        }
        assert_eq!(last, Duration::from_secs(10));
    }
}
