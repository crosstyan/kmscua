use std::ops::Deref;
use std::sync::LazyLock;
use std::time::Instant;

use anyhow::{Context, Result};
use image::{codecs::jpeg::JpegEncoder, ImageBuffer, ImageEncoder, Rgba, RgbaImage};
use kmscua::{CursorInfo, ImageFormat, Rect, ScreenshotInfo};

pub struct Shot<B = Vec<u8>> {
    pub rgba: ImageBuffer<Rgba<u8>, B>,
    pub origin: (i32, i32),
    pub cursor: Option<CursorInfo>,
    pub grab_ms: f32,
}

pub fn finish<B: Deref<Target = [u8]>>(
    shot: Shot<B>,
    max_side: Option<u32>,
    format: ImageFormat,
    quality: Option<u8>,
) -> Result<(ScreenshotInfo, Vec<u8>)> {
    let t0 = Instant::now();
    let (sw, sh) = shot.rgba.dimensions();
    let side = sw.max(sh);
    let scaled = max_side.filter(|&m| m > 0 && m < side).map(|m| downscale_to(&shot.rgba, m)).transpose()?;
    let (w, h, bytes) = match &scaled {
        Some(image) => (image.width(), image.height(), image.as_ref()),
        None => (sw, sh, &shot.rgba.as_raw()[..]),
    };
    let scale = side as f32 / w.max(h) as f32;
    let buf = encode(bytes, w, h, format, quality)?;
    let info = ScreenshotInfo {
        width: w,
        height: h,
        source_width: sw,
        source_height: sh,
        scale,
        origin_x: shot.origin.0,
        origin_y: shot.origin.1,
        mime: format.mime().to_string(),
        cursor: shot.cursor,
        grab_ms: shot.grab_ms,
        encode_ms: t0.elapsed().as_secs_f32() * 1000.0,
        layout_rev: 0,
    };
    Ok((info, buf))
}

fn encode(bytes: &[u8], w: u32, h: u32, format: ImageFormat, quality: Option<u8>) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity((w * h) as usize);
    match format {
        ImageFormat::Png => {
            let enc = image::codecs::png::PngEncoder::new_with_quality(
                &mut buf,
                image::codecs::png::CompressionType::Fast,
                image::codecs::png::FilterType::Sub,
            );
            enc.write_image(bytes, w, h, image::ExtendedColorType::Rgba8).context("encode png")?;
        }
        ImageFormat::Jpeg => {
            let view = ImageBuffer::<Rgba<u8>, _>::from_raw(w, h, bytes).context("short RGBA view")?;
            let mut enc = JpegEncoder::new_with_quality(&mut buf, quality.unwrap_or(85).clamp(1, 100));
            enc.encode_image(&view).context("encode jpeg")?;
        }
    }
    Ok(buf)
}

pub fn downscale_to<B: Deref<Target = [u8]>>(
    src: &ImageBuffer<Rgba<u8>, B>,
    max_side: u32,
) -> Result<RgbaImage> {
    let (w, h) = src.dimensions();
    let side = w.max(h);
    let max_side = max_side.min(side);
    let scale =
        |v| ((u64::from(v) * u64::from(max_side) + u64::from(side / 2)) / u64::from(side)).max(1) as u32;
    let (width, height) = (scale(w), scale(h));
    let mut out = RgbaImage::new(width, height);
    resize_into(src, &mut out, Rect { x: 0, y: 0, width, height })?;
    Ok(out)
}

pub fn resize_into<B: Deref<Target = [u8]>>(
    src: &ImageBuffer<Rgba<u8>, B>,
    out: &mut RgbaImage,
    dest: Rect,
) -> Result<()> {
    use fast_image_resize as fr;
    let (sw, sh) = src.dimensions();
    let Rect { x, y, width, height } = dest;
    anyhow::ensure!(width > 0 && height > 0, "empty resize target");
    let input = fr::images::ImageRef::new(sw, sh, src.as_raw(), fr::PixelType::U8x4)?;
    let mut image =
        fr::images::Image::from_slice_u8(out.width(), out.height(), out.as_mut(), fr::PixelType::U8x4)?;
    let mut dst = fr::images::CroppedImageMut::new(&mut image, x.try_into()?, y.try_into()?, width, height)?;
    let filter =
        if sw % width == 0 && sh % height == 0 { fr::FilterType::Box } else { fr::FilterType::Bilinear };
    let opts = fr::ResizeOptions::new().use_alpha(false).resize_alg(fr::ResizeAlg::Convolution(filter));
    static WORKERS: LazyLock<Result<rayon::ThreadPool, rayon::ThreadPoolBuildError>> = LazyLock::new(|| {
        let mut builder = rayon::ThreadPoolBuilder::new();
        if std::env::var_os("RAYON_NUM_THREADS").is_none() {
            builder = builder.num_threads(std::thread::available_parallelism().map_or(1, |n| n.get().min(4)));
        }
        builder.build()
    });
    let pool = WORKERS.as_ref().map_err(|e| anyhow::anyhow!("resize workers: {e}"))?;
    Ok(pool.install(|| fr::Resizer::new().resize(&input, &mut dst, &opts))?)
}

pub fn clamp_rect(r: Rect, fw: u32, fh: u32) -> Option<Rect> {
    let x0 = r.x.max(0) as u32;
    let y0 = r.y.max(0) as u32;
    let x1 = (r.x as i64 + r.width as i64).clamp(0, fw as i64) as u32;
    let y1 = (r.y as i64 + r.height as i64).clamp(0, fh as i64) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(Rect { x: x0 as i32, y: y0 as i32, width: x1 - x0, height: y1 - y0 })
}

pub fn composite_cursor(
    img: &mut impl image::GenericImage<Pixel = Rgba<u8>>,
    region: &Rect,
    c: &CursorInfo,
    px: &[u32],
) {
    let (w, h) = img.dimensions();
    for row in 0..c.height {
        let y = c.y + row as i32 - region.y;
        if y < 0 || y >= h as i32 {
            continue;
        }
        for col in 0..c.width {
            let x = c.x + col as i32 - region.x;
            if x < 0 || x >= w as i32 {
                continue;
            }
            let Some(&cur) = px.get((row * c.width + col) as usize) else {
                continue;
            };
            let a = (cur >> 24) & 0xff;
            if a == 0 {
                continue;
            }
            let cb = cur & 0xff;
            let cg = (cur >> 8) & 0xff;
            let cr = (cur >> 16) & 0xff;
            let mut p = img.get_pixel(x as u32, y as u32);
            let inv = 255 - a;
            p[0] = (cr + p[0] as u32 * inv / 255).min(255) as u8;
            p[1] = (cg + p[1] as u32 * inv / 255).min(255) as u8;
            p[2] = (cb + p[2] as u32 * inv / 255).min(255) as u8;
            p[3] = 0xff;
            img.put_pixel(x as u32, y as u32, p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_reports_scale_like_cuad() {
        let shot = Shot { rgba: RgbaImage::new(3840, 2160), origin: (0, 0), cursor: None, grab_ms: 0.0 };
        let (info, png) = finish(shot, Some(1920), ImageFormat::Png, None).unwrap();
        assert_eq!((info.width, info.height), (1920, 1080));
        assert_eq!((info.source_width, info.source_height), (3840, 2160));
        assert_eq!(info.scale, 2.0);
        assert!(!png.is_empty());
    }

    #[test]
    fn clamp_rect_clips() {
        let r = clamp_rect(Rect { x: -10, y: 5, width: 50, height: 2000 }, 100, 100).unwrap();
        assert_eq!((r.x, r.y, r.width, r.height), (0, 5, 40, 95));
        assert!(clamp_rect(Rect { x: 200, y: 0, width: 5, height: 5 }, 100, 100).is_none());
    }
}

#[test]
fn thin_crops_keep_the_last_source_pixel() {
    for (w, h) in [(1, 161), (161, 1)] {
        let mut src = RgbaImage::from_pixel(w, h, image::Rgba([0, 0, 0, 255]));
        src.put_pixel(w - 1, h - 1, image::Rgba([255, 0, 0, 255]));
        let dst = downscale_to(&src, 16).unwrap();
        assert_eq!(dst.dimensions(), (w.min(16), h.min(16)));
        assert!(dst.get_pixel(dst.width() - 1, dst.height() - 1)[0] > 0);
    }
}
