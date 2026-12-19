//! Sample in daemon capture time. Repeated samples in one interval are
//! skipped. A stalled stream breaks the timeline instead of inventing motion.
use super::Clip;
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use image::{codecs::jpeg::JpegEncoder, imageops, RgbaImage};
use std::collections::VecDeque;

pub(super) struct Timeline {
    fps: u8,
    limit: usize,
    side: u32,
    origin: Option<u64>,
    slot: u64,
    samples: VecDeque<String>,
}

impl Timeline {
    pub(super) fn new(seconds: u8, fps: u8, side: u32) -> Self {
        let fps = fps.min(4);
        Self {
            fps,
            limit: usize::from(seconds) * usize::from(fps),
            side: side.min(768),
            origin: None,
            slot: 0,
            samples: VecDeque::new(),
        }
    }

    fn index(&self, at: u64) -> Result<u64> {
        let start = self.origin.unwrap_or(at);
        ensure!(at >= start, "scanout clock reset");
        Ok((at - start).saturating_mul(u64::from(self.fps)) / 1_000_000)
    }

    pub(super) fn due(&self, at: u64) -> Result<bool> {
        let index = self.index(at)?;
        ensure!(index >= self.slot, "out-of-order scanout");
        Ok(self.origin.is_none() || index > self.slot)
    }

    pub(super) fn push(&mut self, at: u64, image: &RgbaImage) -> Result<()> {
        let index = self.index(at)?;
        ensure!(
            self.origin.is_none() || index == self.slot + 1,
            "gap in visual history, reduce --fps or omit --lookback"
        );
        self.origin.get_or_insert(at);
        self.slot = index;
        let (w, h) = image.dimensions();
        let side = self.side.min(w.max(h));
        let size = |n: u32| (u64::from(n) * u64::from(side) / u64::from(w.max(h))).max(1) as u32;
        let scaled = imageops::resize(image, size(w), size(h), imageops::FilterType::Nearest);
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 80)
            .encode_image(&image::DynamicImage::ImageRgba8(scaled).into_rgb8())?;
        ensure!(jpeg.len() <= 1024 * 1024, "history frame exceeds budget");
        if self.samples.len() == self.limit {
            self.samples.pop_front();
        }
        self.samples.push_back(STANDARD.encode(jpeg));
        Ok(())
    }

    pub(super) fn snapshot(&self) -> Option<Clip> {
        (self.samples.len() == self.limit).then(|| Clip {
            fps: self.fps,
            frames: self.samples.iter().cloned().collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clips_are_bounded_and_frozen_per_observation() -> Result<()> {
        let mut t = Timeline::new(1, 12, 1280);
        for i in 0..4 {
            let at = 100_000 + i * 250_000;
            assert!(t.due(at)?);
            assert!(t.snapshot().is_none());
            t.push(
                at,
                &RgbaImage::from_pixel(8, 4, image::Rgba([i as u8 * 60, 0, 0, 255])),
            )?;
            assert!(!t.due(at + 100_000)?);
        }
        let first = t.snapshot().unwrap();
        assert_eq!(first.fps, 4);
        t.push(1_100_000, &RgbaImage::new(8, 4))?;
        let second = t.snapshot().unwrap();
        assert_eq!(second.frames.len(), 4);
        assert_eq!(first.frames[1..], second.frames[..3]);
        assert_ne!(first.frames[0], second.frames[0]);
        assert!(t.push(2_000_000, &RgbaImage::new(8, 4)).is_err());
        Ok(())
    }
}
