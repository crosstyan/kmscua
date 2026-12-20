//! L0 visual-change detector: 64×36 Rec.601 luma dirty-grid.
//!
//! Computes coarse per-cell mean luminance so settle loops and `--watch`
//! filters ignore JPEG quantization jitter and single-pixel cursor/caret blink
//! while detecting meaningful screen updates in <1 ms.

use std::collections::VecDeque;

use anyhow::{Context, Result};
use image::{ImageFormat, RgbImage, RgbaImage};
use kmscua_proto::Rect;

pub(crate) const GRID_W: usize = 64;
pub(crate) const GRID_H: usize = 36;
pub(crate) const GRID_CELLS: usize = GRID_W * GRID_H;
pub(crate) const DEFAULT_THRESHOLD: u8 = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LumaGrid {
    cells: [u8; GRID_CELLS],
    width: u32,
    height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GridDiff {
    pub changed_cells: usize,
    pub changed_ratio: f32,
    pub dirty_rects: Vec<Rect>,
}

#[inline]
fn rec601_luma(r: u8, g: u8, b: u8) -> u64 {
    // 0.299 R + 0.587 G + 0.114 B scaled by 256 (77 + 150 + 29 = 256).
    (77 * u64::from(r) + 150 * u64::from(g) + 29 * u64::from(b) + 128) >> 8
}

impl LumaGrid {
    pub fn from_jpeg(jpeg: &[u8]) -> Result<Self> {
        let img = image::load_from_memory_with_format(jpeg, ImageFormat::Jpeg)
            .context("decode JPEG for luma grid")?
            .to_rgb8();
        Ok(Self::from_rgb(&img))
    }

    #[allow(dead_code)]
    pub fn from_rgba(rgba: &RgbaImage) -> Self {
        Self::from_raw_channels(rgba.as_raw(), rgba.width(), rgba.height(), 4)
    }

    pub fn from_rgb(rgb: &RgbImage) -> Self {
        Self::from_raw_channels(rgb.as_raw(), rgb.width(), rgb.height(), 3)
    }

    fn from_raw_channels(raw: &[u8], width: u32, height: u32, stride: usize) -> Self {
        let mut cells = [0u8; GRID_CELLS];
        if width == 0 || height == 0 {
            return Self {
                cells,
                width,
                height,
            };
        }
        let w = width as usize;
        let h = height as usize;
        let mut sums = [0u64; GRID_CELLS];
        let mut counts = [0u32; GRID_CELLS];

        if w >= GRID_W && h >= GRID_H {
            for y in 0..h {
                let gy = (y * GRID_H) / h;
                let row_base = gy * GRID_W;
                let row_px = &raw[y * w * stride..(y + 1) * w * stride];
                for x in 0..w {
                    let gx = (x * GRID_W) / w;
                    let off = x * stride;
                    let idx = row_base + gx;
                    sums[idx] += rec601_luma(row_px[off], row_px[off + 1], row_px[off + 2]);
                    counts[idx] += 1;
                }
            }
            for i in 0..GRID_CELLS {
                if counts[i] > 0 {
                    cells[i] = ((sums[i] + u64::from(counts[i]) / 2) / u64::from(counts[i])) as u8;
                }
            }
        } else {
            // Very small image (< 64x36): sample nearest pixel per cell.
            for gy in 0..GRID_H {
                let y = ((gy * h) / GRID_H).min(h - 1);
                for gx in 0..GRID_W {
                    let x = ((gx * w) / GRID_W).min(w - 1);
                    let off = (y * w + x) * stride;
                    cells[gy * GRID_W + gx] =
                        rec601_luma(raw[off], raw[off + 1], raw[off + 2]) as u8;
                }
            }
        }

        Self {
            cells,
            width,
            height,
        }
    }

    /// Compare `prev` against `curr` with per-cell luma threshold (default [`DEFAULT_THRESHOLD`]).
    pub fn diff(prev: &Self, curr: &Self, threshold: u8) -> GridDiff {
        let mut changed = [false; GRID_CELLS];
        let mut changed_cells = 0usize;
        for i in 0..GRID_CELLS {
            let delta = prev.cells[i].abs_diff(curr.cells[i]);
            if delta >= threshold && delta > 0 {
                changed[i] = true;
                changed_cells += 1;
            }
        }
        let dirty_rects = if changed_cells == 0 {
            Vec::new()
        } else {
            merge_dirty_rects(&changed, curr.width.max(prev.width), curr.height.max(prev.height))
        };
        GridDiff {
            changed_cells,
            changed_ratio: changed_cells as f32 / GRID_CELLS as f32,
            dirty_rects,
        }
    }
}

fn merge_dirty_rects(changed: &[bool; GRID_CELLS], width: u32, height: u32) -> Vec<Rect> {
    let mut visited = [false; GRID_CELLS];
    let mut rects = Vec::new();
    let mut queue = VecDeque::new();

    for gy in 0..GRID_H {
        for gx in 0..GRID_W {
            let start = gy * GRID_W + gx;
            if !changed[start] || visited[start] {
                continue;
            }
            visited[start] = true;
            queue.push_back((gx, gy));
            let (mut min_x, mut max_x) = (gx, gx);
            let (mut min_y, mut max_y) = (gy, gy);

            while let Some((cx, cy)) = queue.pop_front() {
                min_x = min_x.min(cx);
                max_x = max_x.max(cx);
                min_y = min_y.min(cy);
                max_y = max_y.max(cy);

                for (nx, ny) in [
                    (cx.wrapping_sub(1), cy),
                    (cx + 1, cy),
                    (cx, cy.wrapping_sub(1)),
                    (cx, cy + 1),
                ] {
                    if nx < GRID_W && ny < GRID_H {
                        let idx = ny * GRID_W + nx;
                        if changed[idx] && !visited[idx] {
                            visited[idx] = true;
                            queue.push_back((nx, ny));
                        }
                    }
                }
            }

            let px0 = ((min_x as u64 * u64::from(width)) / GRID_W as u64) as u32;
            let py0 = ((min_y as u64 * u64::from(height)) / GRID_H as u64) as u32;
            let px1 = (((max_x as u64 + 1) * u64::from(width)).div_ceil(GRID_W as u64) as u32)
                .min(width);
            let py1 = (((max_y as u64 + 1) * u64::from(height)).div_ceil(GRID_H as u64) as u32)
                .min(height);
            rects.push(Rect {
                x: px0 as i32,
                y: py0 as i32,
                width: px1.saturating_sub(px0).max(1),
                height: py1.saturating_sub(py0).max(1),
            });
        }
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::jpeg::JpegEncoder, Rgba};

    #[test]
    fn identical_and_subthreshold_images_report_zero_changes() {
        let base = RgbaImage::from_pixel(640, 360, Rgba([100, 100, 100, 255]));
        let slight = RgbaImage::from_pixel(640, 360, Rgba([108, 108, 108, 255]));
        let g1 = LumaGrid::from_rgba(&base);
        let g2 = LumaGrid::from_rgba(&base);
        let g3 = LumaGrid::from_rgba(&slight);

        let d_same = LumaGrid::diff(&g1, &g2, DEFAULT_THRESHOLD);
        assert_eq!(d_same.changed_cells, 0);
        assert_eq!(d_same.changed_ratio, 0.0);
        assert!(d_same.dirty_rects.is_empty());

        let d_slight = LumaGrid::diff(&g1, &g3, DEFAULT_THRESHOLD);
        assert_eq!(d_slight.changed_cells, 0);
        assert!(d_slight.dirty_rects.is_empty());
    }

    #[test]
    fn localized_changes_produce_separate_dirty_rects() {
        let prev = RgbaImage::from_pixel(640, 360, Rgba([20, 20, 20, 255]));
        let mut curr = prev.clone();
        // Region A: top-left 40x30 -> 4x3 cells = 12 cells.
        for y in 0..30 {
            for x in 0..40 {
                curr.put_pixel(x, y, Rgba([240, 240, 240, 255]));
            }
        }
        // Region B: bottom-right 20x20 -> 2x2 cells = 4 cells.
        for y in 340..360 {
            for x in 620..640 {
                curr.put_pixel(x, y, Rgba([240, 240, 240, 255]));
            }
        }

        let diff = LumaGrid::diff(
            &LumaGrid::from_rgba(&prev),
            &LumaGrid::from_rgba(&curr),
            DEFAULT_THRESHOLD,
        );
        assert_eq!(diff.changed_cells, 16);
        assert!((diff.changed_ratio - (16.0 / 2304.0)).abs() < 1e-6);
        assert_eq!(diff.dirty_rects.len(), 2);
        assert_eq!(
            diff.dirty_rects[0],
            Rect { x: 0, y: 0, width: 40, height: 30 }
        );
        assert_eq!(
            diff.dirty_rects[1],
            Rect { x: 620, y: 340, width: 20, height: 20 }
        );
    }

    #[test]
    fn jpeg_roundtrip_detects_change() -> Result<()> {
        let encode = |img: &RgbImage| -> Result<Vec<u8>> {
            let mut buf = Vec::new();
            JpegEncoder::new_with_quality(&mut buf, 85).encode_image(img)?;
            Ok(buf)
        };
        let a = RgbImage::from_pixel(320, 180, image::Rgb([30, 30, 30]));
        let mut b = a.clone();
        for y in 40..90 {
            for x in 60..140 {
                b.put_pixel(x, y, image::Rgb([230, 230, 230]));
            }
        }
        let ga = LumaGrid::from_jpeg(&encode(&a)?)?;
        let gb = LumaGrid::from_jpeg(&encode(&b)?)?;
        let diff = LumaGrid::diff(&ga, &gb, DEFAULT_THRESHOLD);
        assert!(diff.changed_cells > 0);
        assert_eq!(diff.dirty_rects.len(), 1);
        Ok(())
    }
}
