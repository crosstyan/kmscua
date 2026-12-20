//! The source owns the display selection for a whole task. All crops stay
//! inside that selection, even when the planner asks to inspect a crop again.

use std::path::Path;

use anyhow::{ensure, Context, Result};
use image::{codecs::jpeg::JpegEncoder, DynamicImage};
use kmscua_mcp::{private_desktop::PrivateDesktop, Backend};
use kmscua_proto::{Client, ImageFormat, Rect, Request, ScreenshotInfo, Status};
use serde::Deserialize;

use super::{seat, Options};

#[derive(Deserialize)]
pub(crate) struct Crop {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Crop {
    pub fn resolve(&self, info: &ScreenshotInfo) -> Result<Rect> {
        let axis =
            |start: f64, length: f64, size: u32, source: u32, origin: i32| -> Result<(i32, u32)> {
                ensure!(
                    start >= 0. && length > 0. && start + length <= f64::from(size),
                    "inspection outside image"
                );
                let scale = f64::from(source) / f64::from(size);
                let lo = (start * scale).floor() as u32;
                let hi = (((start + length) * scale).ceil() as u32).min(source);
                ensure!(hi > lo, "empty inspection");
                Ok((i32::try_from(i64::from(origin) + i64::from(lo))?, hi - lo))
            };
        let (x, width) = axis(
            self.x,
            self.width,
            info.width,
            info.source_width,
            info.origin_x,
        )?;
        let (y, height) = axis(
            self.y,
            self.height,
            info.height,
            info.source_height,
            info.origin_y,
        )?;
        Ok(Rect {
            x,
            y,
            width,
            height,
        })
    }
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct Clip {
    pub fps: u8,
    pub frames: Vec<String>,
}

pub(crate) struct Frame {
    pub clip: Option<Clip>,
    pub info: ScreenshotInfo,
    pub jpeg: Vec<u8>,
}

enum Capture<'a> {
    File(DynamicImage),
    Private(PrivateDesktop),
    Snapshot(&'a Client),
    #[cfg(feature = "live-stream")]
    Stream(super::feed::Feed),
}

pub(crate) struct Source<'a> {
    pub full: Rect,
    pub revision: u64,
    pub session: Option<String>,
    capture: Capture<'a>,
    max_side: u32,
}

pub(crate) fn select_display(
    client: &Client,
    name: &str,
    execute: bool,
) -> Result<(String, u64, Rect)> {
    let session = seat::active()?;
    let status: Status = client.call(&Request::Status)?.data()?;
    ensure!(
        status.layout_rev != 0,
        "cannot verify live layout, update cuad and stop any active recording"
    );
    ensure!(
        status.pointer_device == "kmscua absolute pointer",
        "live desktop supports seat0 only"
    );
    if execute {
        ensure!(
            status
                .displays
                .iter()
                .filter(|d| d.active)
                .all(|d| d.desktop.is_some()),
            "unplaced active display, run cua layout before using --execute"
        );
    }
    let full = status
        .displays
        .iter()
        .find(|d| d.active && d.name == name)
        .and_then(|d| d.desktop)
        .context("display is inactive or unplaced, check cua displays and cua layout")?;
    // Screenshot composites every head intersecting the request. Do not
    // share a mirrored or overlapping output under another connector's name.
    let intersects = |other: Rect| {
        let crosses = |a: i32, n: u32, b: i32, m: u32| {
            i64::from(a) < i64::from(b) + i64::from(m) && i64::from(b) < i64::from(a) + i64::from(n)
        };
        crosses(full.x, full.width, other.x, other.width)
            && crosses(full.y, full.height, other.y, other.height)
    };
    ensure!(
        status
            .displays
            .iter()
            .filter_map(|d| d.desktop)
            .filter(|r| intersects(*r))
            .count()
            == 1,
        "cannot isolate an overlapping display"
    );
    Ok((session, status.layout_rev, full))
}

impl<'a> Source<'a> {
    pub fn open(client: &'a Client, private_dir: Option<&Path>, opts: &Options) -> Result<Self> {
        let max_side = opts.max_side;
        if let Some(path) = &opts.image {
            ensure!(!opts.execute && !opts.stream, "files are for guidance only");
            ensure!(
                private_dir.is_none(),
                "--image cannot be combined with --private"
            );
            let image = image::open(path).context("open reference image")?;
            return Ok(Self {
                full: Rect {
                    x: 0,
                    y: 0,
                    width: image.width(),
                    height: image.height(),
                },
                revision: 0,
                session: None,
                capture: Capture::File(image),
                max_side,
            });
        }
        if let Some(dir) = private_dir {
            ensure!(
                opts.display.is_none(),
                "--private cannot be combined with --display"
            );
            ensure!(
                !opts.stream,
                "--stream is only supported on physical displays, not --private"
            );
            let desktop = PrivateDesktop::open(dir)?;
            let full = desktop.region();
            return Ok(Self {
                full,
                revision: 1,
                session: None,
                capture: Capture::Private(desktop),
                max_side,
            });
        }
        let name = opts
            .display
            .as_ref()
            .context("specify --display, --private, or --image")?;
        let (session, revision, full) = select_display(client, name, opts.execute)?;
        let capture = if opts.stream {
            #[cfg(feature = "live-stream")]
            {
                Capture::Stream(super::feed::Feed::open(
                    client.socket_path(),
                    opts,
                    full,
                    session.clone(),
                )?)
            }
            #[cfg(not(feature = "live-stream"))]
            anyhow::bail!("rebuild with --features cua/live-stream to receive DMA-BUFs")
        } else {
            Capture::Snapshot(client)
        };
        Ok(Self {
            full,
            session: Some(session),
            revision,
            capture,
            max_side,
        })
    }

    pub fn is_static_file(&self) -> bool {
        matches!(self.capture, Capture::File(_))
    }

    pub fn private_desktop(&self) -> Option<&PrivateDesktop> {
        match &self.capture {
            Capture::Private(d) => Some(d),
            _ => None,
        }
    }

    pub fn check(&self) -> Result<()> {
        if let Some(id) = &self.session {
            ensure!(seat::active()? == *id, "active session changed");
        }
        Ok(())
    }

    pub fn grab(&self, region: Rect) -> Result<Frame> {
        let x = u32::try_from(i64::from(region.x) - i64::from(self.full.x))?;
        let y = u32::try_from(i64::from(region.y) - i64::from(self.full.y))?;
        ensure!(
            region.width > 0
                && region.height > 0
                && x.checked_add(region.width)
                    .is_some_and(|end| end <= self.full.width)
                && y.checked_add(region.height)
                    .is_some_and(|end| end <= self.full.height),
            "crop outside selected display"
        );
        self.check()?;
        let frame = match &self.capture {
            Capture::File(image) => encode(image, x, y, region, self.max_side)?,
            Capture::Private(desktop) => {
                let reply = desktop.call(&Request::Screenshot {
                    region: Some(region),
                    max_side: Some(self.max_side),
                    quality: Some(85),
                    format: ImageFormat::Jpeg,
                    cursor: Some(false),
                })?;
                let info: ScreenshotInfo = reply.data()?;
                Frame {
                    clip: None,
                    info,
                    jpeg: reply.payload,
                }
            }
            #[cfg(feature = "live-stream")]
            Capture::Stream(feed) => {
                let (rev, image, clip) = feed.fresh()?;
                ensure!(rev == self.revision, "scanout layout changed");
                let mut frame = encode(
                    &DynamicImage::ImageRgba8(image),
                    x,
                    y,
                    region,
                    self.max_side,
                )?;
                // A crop follow-up has a different coordinate system and scope.
                if region == self.full {
                    frame.clip = clip;
                }
                frame
            }
            Capture::Snapshot(client) => {
                let reply = client.call(&Request::Screenshot {
                    region: Some(region),
                    max_side: Some(self.max_side),
                    quality: Some(85),
                    format: ImageFormat::Jpeg,
                    cursor: Some(false),
                })?;
                ensure!(
                    reply.header.data["layout_rev"].as_u64() == Some(self.revision),
                    "scanout layout changed"
                );
                let info: ScreenshotInfo = reply.data()?;
                ensure!(
                    (
                        info.origin_x,
                        info.origin_y,
                        info.source_width,
                        info.source_height
                    ) == (region.x, region.y, region.width, region.height),
                    "unexpected screenshot region"
                );
                Frame {
                    clip: None,
                    info,
                    jpeg: reply.payload,
                }
            }
        };
        self.check()?;
        Ok(frame)
    }
}

pub(crate) fn encode_jpeg(image: &DynamicImage, max_side: u32) -> Result<Vec<u8>> {
    let region = Rect {
        x: 0,
        y: 0,
        width: image.width(),
        height: image.height(),
    };
    Ok(encode(image, 0, 0, region, max_side)?.jpeg)
}

fn encode(image: &DynamicImage, x: u32, y: u32, region: Rect, max_side: u32) -> Result<Frame> {
    let mut pixels = image.crop_imm(x, y, region.width, region.height);
    if region.width.max(region.height) > max_side {
        pixels = pixels.thumbnail(max_side, max_side);
    }
    let (width, height) = (pixels.width(), pixels.height());
    let mut jpeg = vec![];
    JpegEncoder::new_with_quality(&mut jpeg, 85).encode_image(&pixels.to_rgb8())?;
    Ok(Frame {
        clip: None,
        jpeg,
        info: ScreenshotInfo {
            width,
            height,
            source_width: region.width,
            source_height: region.height,
            scale: region.width.max(region.height) as f32 / width.max(height) as f32,
            origin_x: region.x,
            origin_y: region.y,
            mime: "image/jpeg".into(),
            cursor: None,
            grab_ms: 0.,
            encode_ms: 0.,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_crop_stays_on_selected_monitor() {
        let mut info = encode(
            &DynamicImage::new_rgb8(400, 200),
            0,
            0,
            Rect {
                x: -400,
                y: 10,
                width: 400,
                height: 200,
            },
            200,
        )
        .unwrap()
        .info;
        let mut crop = Crop {
            x: 5.,
            y: 10.,
            width: 30.,
            height: 40.,
        };
        assert_eq!(
            crop.resolve(&info).unwrap(),
            Rect {
                x: -390,
                y: 30,
                width: 60,
                height: 80
            }
        );
        crop.x = 175.;
        assert!(crop.resolve(&info).is_err());
        info.origin_x = i32::MAX;
        crop.x = 1.;
        assert!(crop.resolve(&info).is_err());
    }
}
