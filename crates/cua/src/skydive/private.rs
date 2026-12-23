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

struct Pointer {
    window: u64,
    position: (i32, i32),
    moved_at: Option<Instant>,
}

pub(super) struct Desktop {
    inner: PrivateDesktop,
    pub region: Rect,
    focus: Option<u64>,
    pointer: Option<Pointer>,
}

impl Desktop {
    pub fn open(dir: &Path) -> Result<Self> {
        let inner = PrivateDesktop::open(dir)?;
        let region = inner.region();
        Ok(Self {
            inner,
            region,
            focus: None,
            pointer: None,
        })
    }

    pub fn clear(&mut self) {
        self.focus = None;
        self.pointer = None;
    }

    fn captured(&mut self, focus: Option<u64>) {
        self.focus = focus;
        // An ordinary video tick can also land between a move and a click.
        // Never carry implicit coordinates into a different window.
        self.pointer = self.pointer.take().filter(|p| Some(p.window) == focus);
        if let Some(pointer) = &mut self.pointer {
            pointer.moved_at = None;
        }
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
        let Some(moved_at) = self.pointer.as_mut().and_then(|p| p.moved_at.take()) else {
            return Ok(false);
        };
        if !matches!(gesture, Gesture::Click { at: None, .. })
            || moved_at.elapsed() >= Duration::from_secs(1)
        {
            return Ok(false);
        }
        self.next(size, true)?;
        if self.pointer.is_none() || moved_at.elapsed() >= Duration::from_secs(1) {
            self.clear();
            return Ok(false);
        }
        Ok(true)
    }

    pub fn execute(&mut self, gesture: &Gesture) -> Result<()> {
        let target = self
            .focus
            .take()
            .context("no stable focused private window")?;
        let button = |b: &Button| match b {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
        };
        let current = self.pointer.as_ref().map(|p| p.position);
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
        self.pointer = position.map(|position| Pointer {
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
            let pointer = d.pointer.as_mut().unwrap();
            if changed_focus {
                pointer.window += 1;
            } else {
                *pointer.moved_at.as_mut().unwrap() -= Duration::from_secs(2);
            }
            assert!(!d.refresh_click(&click, size)?);
            assert!(d.execute(&click).is_err());
        }
        // A regular frame can land between requests. Keep the coordinates
        // in the original window but consume the extra-capture allowance.
        d.next(size, true)?;
        d.execute(&Gesture::Move { x: 40, y: 40 })?;
        d.next(size, true)?;
        let pointer = d.pointer.as_mut().unwrap();
        assert_eq!(pointer.position, (40, 40));
        assert!(pointer.moved_at.is_none());
        pointer.window += 1;
        d.next(size, true)?;
        assert!(d.focus.is_some() && d.pointer.is_none());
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
