//! All capture and input for a private session stays on its own Unix socket.
use super::gesture::Gesture;
use anyhow::{ensure, Context, Result};
use image::{ImageFormat, ImageReader, RgbaImage};
use kmscua_proto::{Button, Rect};
use std::{
    io::{Cursor, Read, Write},
    net::Shutdown,
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::Path,
    time::{Duration, Instant},
};

struct Pointer {
    window: u64,
    position: (i32, i32),
    moved_at: Option<Instant>,
}

pub(super) struct Desktop {
    dir: std::path::PathBuf,
    inode: u64,
    pub region: Rect,
    focus: Option<u64>,
    pointer: Option<Pointer>,
}
impl Desktop {
    pub fn open(dir: &Path) -> Result<Self> {
        let metadata = dir.symlink_metadata()?;
        ensure!(
            metadata.is_dir()
                && metadata.mode() & 0o077 == 0
                && metadata.uid() == std::fs::metadata("/proc/self")?.uid(),
            "expected your own private session directory"
        );
        let mut session = Self {
            dir: dir.to_owned(),
            inode: dir.join("control.sock").symlink_metadata()?.ino(),
            region: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            focus: None,
            pointer: None,
        };
        #[derive(serde::Deserialize)]
        struct Info {
            backend: String,
            width: u32,
            height: u32,
        }
        let info: Info = serde_json::from_slice(&session.request(&["info"], 1024)?)?;
        ensure!(
            info.backend == "sway"
                && (160..=4096).contains(&info.width)
                && (120..=4096).contains(&info.height),
            "unsupported private output"
        );
        session.region.width = info.width;
        session.region.height = info.height;
        Ok(session)
    }

    fn request(&self, args: &[&str], limit: u64) -> Result<Vec<u8>> {
        let path = self.dir.join("control.sock");
        ensure!(
            path.symlink_metadata()?.ino() == self.inode,
            "private session replaced"
        );
        let mut conn = UnixStream::connect(path)?;
        let limit_time = Some(Duration::from_secs(3));
        conn.set_read_timeout(limit_time)?;
        conn.set_write_timeout(limit_time)?;
        conn.write_all(&serde_json::to_vec(args)?)?;
        conn.shutdown(Shutdown::Write)?;
        let mut status = [0];
        conn.read_exact(&mut status)?;
        ensure!(status == *b"+", "private desktop refused request");
        let mut response = vec![];
        conn.take(limit + 1).read_to_end(&mut response)?;
        ensure!(response.len() as u64 <= limit, "private response too large");
        Ok(response)
    }

    fn focused(&self) -> Result<Option<u64>> {
        let info: serde_json::Value = serde_json::from_slice(&self.request(&["focus"], 65536)?)?;
        Ok(info["id"].as_u64())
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
        let before = if execute { self.focused()? } else { None };
        let png = self.request(&["frame"], 80 << 20)?;
        let focus = if execute && before == self.focused()? {
            before
        } else {
            None
        };
        let mut reader = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(self.region.width);
        limits.max_image_height = Some(self.region.height);
        reader.limits(limits);
        let frame = reader.decode()?.into_rgba8();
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
        let id = target.to_string();
        let button = |b: &Button| match b {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
        };
        let current = self.pointer.as_ref().map(|p| p.position);
        let pos = |at: Option<(i32, i32)>| at.or(current).context("no private pointer position");
        let send = |args: &[&str]| -> Result<()> {
            let mut cmd = vec!["guard", id.as_str()];
            cmd.extend_from_slice(args);
            ensure!(
                self.request(&cmd, 16)? == b"OK\n",
                "unexpected private input acknowledgement"
            );
            Ok(())
        };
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
            let info: serde_json::Value = serde_json::from_slice(&d.request(&["focus"], 65536)?)?;
            if info["title"] == "Saved: Private GTK" {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        anyhow::bail!("no save receipt from GTK")
    }
}
