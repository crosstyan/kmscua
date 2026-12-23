//! Skydive-specific guarded wrapper around [`kmscua_mcp::private_desktop::PrivateDesktop`].
//!
//! Keeps Skydive's window-ID focus guard and move-then-click deadline contract.

use super::gesture::Gesture;
use anyhow::{ensure, Context, Result};
use image::RgbaImage;
use kmscua_mcp::private_desktop::PrivateDesktop;
use kmscua_proto::{Button, Rect};
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[derive(Default)]
enum Focus {
    #[default]
    Empty,
    Ready { window: u64, position: Option<(i32, i32)> },
    Consumed { window: u64, position: (i32, i32), moved_at: Option<Instant> },
}

pub(super) struct Desktop {
    inner: PrivateDesktop,
    pub region: Rect,
    focus: Focus,
}

impl Desktop {
    pub fn open(dir: &Path) -> Result<Self> {
        let inner = PrivateDesktop::open(dir)?;
        let region = inner.region();
        Ok(Self {
            inner,
            region,
            focus: Focus::Empty,
        })
    }

    pub fn clear(&mut self) {
        self.focus = Focus::Empty;
    }

    fn captured(&mut self, focus: Option<u64>) {
        let Some(window) = focus else { return self.clear() };
        let position = match self.focus {
            Focus::Ready { window: w, position } if w == window => position,
            Focus::Consumed { window: w, position, .. } if w == window => Some(position),
            _ => None,
        };
        self.focus = Focus::Ready { window, position };
    }

    pub fn next(&mut self, size: (u32, u32), execute: bool) -> Result<RgbaImage> {
        let before = if execute {
            self.inner.focused_window_id()?
        } else {
            None
        };
        let frame = self.inner.decode_frame_rgba()?;
        let focus = if execute && before == self.inner.focused_window_id()? {
            before
        } else {
            None
        };
        ensure!(
            frame.dimensions() == (self.region.width, self.region.height),
            "private desktop changed size"
        );
        self.captured(focus);
        if frame.dimensions() == size {
            return Ok(frame);
        }
        Ok(image::imageops::resize(
            &frame,
            size.0,
            size.1,
            image::imageops::FilterType::Nearest,
        ))
    }

    /// Skydive can send a move and its positionless click before the
    /// next video tick. Take an extra local frame and require the same
    /// focused Sway window across the pair. Never reuse a consumed frame.
    pub fn refresh_click(&mut self, gesture: &Gesture, size: (u32, u32)) -> Result<bool> {
        let Focus::Consumed { moved_at, .. } = &mut self.focus else { return Ok(false) };
        let Some(moved_at) = moved_at.take() else {
            return Ok(false);
        };
        if !matches!(gesture, Gesture::Click { at: None, .. })
            || moved_at.elapsed() >= Duration::from_secs(1)
        {
            return Ok(false);
        }
        self.next(size, true)?;
        if !matches!(self.focus, Focus::Ready { position: Some(_), .. }) || moved_at.elapsed() >= Duration::from_secs(1) {
            self.clear();
            return Ok(false);
        }
        Ok(true)
    }

    pub fn execute(&mut self, gesture: &Gesture) -> Result<()> {
        let Focus::Ready { window: target, position: current } = std::mem::take(&mut self.focus) else {
            anyhow::bail!("no stable focused private window");
        };
        let button = |b: &Button| match b {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
        };
        let pos = |at: Option<(i32, i32)>| at.or(current).context("no private pointer position");
        let send = |args: &[&str]| self.inner.guarded_request(target, args);
        let position = match gesture {
            Gesture::Move { x, y } => {
                send(&["move", &x.to_string(), &y.to_string()])?;
                Some((*x, *y))
            }
            Gesture::Click {
                at,
                button: b,
                count,
            } => {
                let (x, y) = pos(*at)?;
                send(&[
                    "click",
                    &x.to_string(),
                    &y.to_string(),
                    button(b),
                    &count.to_string(),
                ])?;
                Some((x, y))
            }
            Gesture::Drag {
                from,
                to: (x, y),
                button: b,
            } => {
                let (a, b0) = pos(*from)?;
                send(&[
                    "drag",
                    &a.to_string(),
                    &b0.to_string(),
                    &x.to_string(),
                    &y.to_string(),
                    button(b),
                ])?;
                Some((*x, *y))
            }
            Gesture::Scroll { at, dx, dy } => {
                let (x, y) = pos(*at)?;
                send(&[
                    "scroll",
                    &x.to_string(),
                    &y.to_string(),
                    &dx.to_string(),
                    &dy.to_string(),
                ])?;
                Some((x, y))
            }
            Gesture::Keys(keys) => {
                send(&["key", &keys.join("+")])?;
                current
            }
            Gesture::Text(text) => {
                send(&["type", text])?;
                current
            }
        };
        self.focus = position.map_or(Focus::Empty, |position| Focus::Consumed {
            window: target,
            position,
            moved_at: matches!(gesture, Gesture::Move { .. }).then(Instant::now),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a disposable private-desktop/demo session at KMSCUA_TEST_PRIVATE"]
    fn click_after_move_requires_the_original_focus_and_deadline() -> Result<()> {
        let mut d = Desktop::open(Path::new(&std::env::var("KMSCUA_TEST_PRIVATE")?))?;
        let size = (640, 360);
        let click = Gesture::Click {
            at: None,
            button: Button::Left,
            count: 1,
        };
        for changed_focus in [true, false] {
            d.next(size, true)?;
            d.execute(&Gesture::Move { x: 40, y: 40 })?;
            let Focus::Consumed { window, moved_at, .. } = &mut d.focus else { panic!() };
            if changed_focus {
                *window += 1;
            } else {
                *moved_at.as_mut().unwrap() -= Duration::from_secs(2);
            }
            assert!(!d.refresh_click(&click, size)?);
            assert!(d.execute(&click).is_err());
        }
        // A regular frame can land between requests. Keep the coordinates
        // in the original window but consume the extra-capture allowance.
        d.next(size, true)?;
        d.execute(&Gesture::Move { x: 40, y: 40 })?;
        d.next(size, true)?;
        let Focus::Ready { window, position } = &mut d.focus else { panic!() };
        assert_eq!(*position, Some((40, 40)));
        *window += 1;
        d.next(size, true)?;
        assert!(matches!(d.focus, Focus::Ready { position: None, .. }));
        assert!(d.execute(&click).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires a disposable private-desktop/demo session at KMSCUA_TEST_PRIVATE"]
    fn type_in_demo() -> Result<()> {
        let mut d = Desktop::open(Path::new(&std::env::var("KMSCUA_TEST_PRIVATE")?))?;
        d.next((640, 360), true)?;
        d.execute(&Gesture::Text("Private GTK".into()))?;
        let enter = Gesture::Keys(vec!["enter".into()]);
        assert!(d.execute(&enter).is_err());
        d.next((640, 360), true)?;
        d.execute(&enter)?;
        for _ in 0..30 {
            let info = d.inner.focus_json()?;
            if info["title"] == "Saved: Private GTK" {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        anyhow::bail!("no save receipt from GTK")
    }
}
