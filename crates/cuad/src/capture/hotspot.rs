//! Passive calibration for KMS cursor planes without HOTSPOT_X/Y.
//! Each head has its own cache. Measurements use native scanout pixels,
//! regardless of the crop, desktop origin or screenshot scale.

use std::collections::{hash_map::DefaultHasher, VecDeque};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use kmscua_proto::{CursorInfo, Rect};

use crate::input::{Motion, MotionTracker};

// Allow time for the compositor to consume the ABS event, then require a
// second read of the same sprite at the same origin before taking a sample.
pub(super) const LAG: Duration = Duration::from_millis(35);
const STABLE: Duration = Duration::from_millis(20);
pub(super) const MAX_AGE: Duration = Duration::from_millis(350);
const CACHE_SIZE: usize = 16;

type Point = (i32, i32);

#[derive(PartialEq, Eq, Clone, Copy)]
struct Shape(u32, u32, u64);

impl Shape {
    fn new(c: &CursorInfo, pixels: &[u32]) -> Self {
        let mut hash = DefaultHasher::new();
        pixels.hash(&mut hash);
        Self(c.width, c.height, hash.finish())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Reading {
    shape: Shape,
    origin: Point,
    motion: Motion,
}

#[derive(Default)]
struct Entry {
    candidate: Option<(Motion, Point)>,
    confirmed: Option<Point>,
}

impl Entry {
    fn record(&mut self, motion: Motion, offset: Point) {
        if let Some((previous, p)) = self.candidate {
            // Repeated clicks on the same spot or a one-pixel wake nudge
            // provide no evidence that the plane followed the ABS pointer.
            let distinct = previous.position.0.abs_diff(motion.position.0) > 2
                || previous.position.1.abs_diff(motion.position.1) > 2;
            if distinct && p.0.abs_diff(offset.0) <= 1 && p.1.abs_diff(offset.1) <= 1 {
                self.confirmed = Some(offset);
                self.candidate = None;
                return;
            }
        }
        self.candidate = Some((motion, offset));
    }
}

#[derive(Default)]
pub(super) struct Calibration {
    pending: Option<(Reading, Instant)>,
    shapes: VecDeque<(Shape, Entry)>,
}

impl Calibration {
    pub(super) fn interrupt(&mut self) {
        self.pending = None;
    }

    pub(super) fn observe(
        &mut self,
        cursor: &mut CursorInfo,
        pixels: &[u32],
        desktop: Rect,
        native: (u32, u32),
        motion: Option<Motion>,
        tracker: &MotionTracker,
    ) {
        let shape = Shape::new(cursor, pixels);
        if let Some(offset) = self.lookup(shape) {
            (cursor.hot_x, cursor.hot_y) = offset;
            self.interrupt();
            if let Some(m) = motion.filter(|m| m.at.elapsed() >= LAG) {
                tracker.consume(m);
            }
            return;
        }
        let Some(motion) = motion else { return };
        let reading = Reading { shape, origin: (cursor.x, cursor.y), motion };
        if !self.settled(reading, Instant::now()) || !tracker.consume(motion) {
            return;
        }
        if let Some(offset) = reading.offset(desktop, native) {
            if let Some(hot) = self.record(shape, motion, offset) {
                (cursor.hot_x, cursor.hot_y) = hot;
            }
        }
    }

    fn settled(&mut self, reading: Reading, now: Instant) -> bool {
        if !(LAG..=MAX_AGE).contains(&now.duration_since(reading.motion.at)) {
            self.interrupt();
            return false;
        }
        if let Some((previous, since)) = self.pending {
            if previous == reading {
                if now.duration_since(since) < STABLE {
                    return false;
                }
                self.interrupt();
                return true;
            }
        }
        self.pending = Some((reading, now));
        false
    }

    fn lookup(&self, shape: Shape) -> Option<Point> {
        self.shapes.iter().find(|(key, _)| *key == shape)?.1.confirmed
    }

    fn record(&mut self, shape: Shape, motion: Motion, offset: Point) -> Option<Point> {
        if let Some((_, entry)) = self.shapes.iter_mut().find(|(key, _)| *key == shape) {
            entry.record(motion, offset);
            return entry.confirmed;
        }
        if self.shapes.len() == CACHE_SIZE {
            self.shapes.pop_front();
        }
        self.shapes.push_back((shape, Entry { candidate: Some((motion, offset)), confirmed: None }));
        None
    }
}

impl Reading {
    /// Map the injected desktop position into this head. Discard samples
    /// outside its placement, or when the point misses the entire sprite.
    fn offset(&self, desktop: Rect, native: (u32, u32)) -> Option<Point> {
        let axis = |position: i32, origin: i32, size: u32, scan: u32, plane: i32, width: u32| {
            let local = i64::from(position) - i64::from(origin);
            if !(0..i64::from(size)).contains(&local) {
                return None;
            }
            let projected = (local as f64 * scan as f64 / size as f64).round() as i64;
            let hot = projected - i64::from(plane);
            (0..i64::from(width)).contains(&hot).then_some(hot as i32)
        };
        let (x, y) = self.motion.position;
        Some((
            axis(x, desktop.x, desktop.width, native.0, self.origin.0, self.shape.0)?,
            axis(y, desktop.y, desktop.height, native.1, self.origin.1, self.shape.1)?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn motion(x: i32) -> Motion {
        Motion { position: (x, 200), at: Instant::now() }
    }

    #[test]
    fn only_recent_stable_plane_samples_count() {
        let mut c = Calibration::default();
        let mut r = Reading { shape: Shape(64, 64, 9), origin: (94, 190), motion: motion(100) };
        let t = |ms| r.motion.at + Duration::from_millis(ms);
        assert!(!c.settled(r, t(10)));
        assert!(!c.settled(r, t(50)));
        assert!(!c.settled(r, t(51)));
        r.origin.0 += 1;
        assert!(!c.settled(r, t(80)));
        assert!(c.settled(r, t(110)));
        assert!(!c.settled(r, t(340)));
        assert!(!c.settled(r, t(390)));
    }

    #[test]
    fn independent_agreement_is_scoped_to_cursor_shape() {
        let mut c = Calibration::default();
        let arrow = Shape(64, 64, 5);
        let text = Shape(64, 64, 6);
        let offset = (5, 11);
        assert_eq!(c.record(arrow, motion(100), offset), None);
        assert_eq!(c.record(arrow, motion(100), offset), None);
        assert_eq!(c.record(text, motion(130), offset), None);
        assert_eq!(c.record(arrow, motion(130), (9, 15)), None);
        assert_eq!(c.record(arrow, motion(160), (9, 14)), Some((9, 14)));
        assert_eq!(c.lookup(text), None);
        assert_eq!(c.lookup(arrow), Some((9, 14)));
        for i in 0..CACHE_SIZE {
            c.record(Shape(32, 32, i as u64), motion(20), offset);
        }
        assert_eq!(c.shapes.len(), CACHE_SIZE);
        assert_eq!(c.lookup(arrow), None);
    }

    #[test]
    fn measures_in_native_coordinates_and_rejects_outliers() {
        let desktop = Rect { x: -1280, y: 100, width: 1280, height: 720 };
        let size = (1920, 1080);
        let mut r = Reading { shape: Shape(64, 64, 0), motion: motion(-1200), origin: (110, 138) };
        assert_eq!(r.offset(desktop, size), Some((10, 12)));
        r.motion = motion(-1280);
        r.origin.0 = -10;
        assert_eq!(r.offset(desktop, size), Some((10, 12)));
        r.motion = motion(-1281);
        assert_eq!(r.offset(desktop, size), None);
        r.motion = motion(-1200);
        assert_eq!(r.offset(desktop, size), None);
    }
}
