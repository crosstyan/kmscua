use std::time::Instant;

use anyhow::{anyhow, bail, Result};
use image::{GenericImage, RgbaImage};
use kmscua::{CursorInfo, DisplayInfo, ImageFormat, LayoutMonitor, Rect, ScreenshotInfo};
use kmscua_pixels::{clamp_rect, composite_cursor, finish, resize_into, Shot};
use libdrmtap::{Config, DrmTap};

use crate::input::MotionTracker;
mod hotspot;

const FOURCC_XR24: u32 = 0x3432_5258;
const FOURCC_AR24: u32 = 0x3432_5241;
const FOURCC_XB24: u32 = 0x3432_4258;
const FOURCC_AB24: u32 = 0x3432_4241;

pub const LAYOUT_COMPOSITOR: &str = "compositor";

struct Head {
    tap: DrmTap,
    info: DisplayInfo,
    hotspots: hotspot::Calibration,
}

impl Head {
    fn read_cursor(&mut self, tracker: &MotionTracker) -> Result<(libdrmtap::Cursor, CursorInfo)> {
        let motion = tracker.latest();
        let c = self.tap.get_cursor().map_err(|e| anyhow!("get_cursor({}): {e}", self.info.name))?;
        let mut info = cursor_info(&c);
        if c.visible() && (c.hot_x(), c.hot_y()) == (-1, -1) {
            if let (Some(px), Some(d)) = (c.pixels(), self.info.desktop) {
                let size = (self.info.width, self.info.height);
                self.hotspots.observe(&mut info, px, d, size, motion, tracker);
            }
        } else {
            self.hotspots.interrupt();
            if let Some(m) = motion.filter(|m| c.visible() && m.at.elapsed() >= hotspot::LAG) {
                tracker.consume(m);
            }
        }
        Ok((c, info))
    }
}

pub struct Capturer {
    device: Option<String>,
    helper: Option<String>,
    only_crtc: u32,
    retry_hotplug: bool,
    heads: Vec<Head>,
    primary: usize,
    cursor_ok: bool,
    gpu_driver: Option<String>,
    monitors: Vec<LayoutMonitor>,
    layout: Option<String>,
    motion: MotionTracker,
}

fn driver_tier(driver: Option<&str>) -> u8 {
    match driver.map(str::trim).filter(|s| !s.is_empty()) {
        Some("vkms") => 0,
        None => 1,
        Some(_) => 2,
    }
}

fn pick_preferred_card<T>(
    candidates: impl IntoIterator<Item = T>,
    mut inspect: impl FnMut(&T) -> Option<(usize, Option<String>)>,
) -> Option<T> {
    let mut best: Option<(u8, usize, T)> = None;
    for candidate in candidates {
        let Some((active_crtcs, driver)) = inspect(&candidate) else {
            continue;
        };
        if active_crtcs == 0 {
            continue;
        }
        let tier = driver_tier(driver.as_deref());
        let replace = match &best {
            None => true,
            Some((best_tier, best_active, _)) => {
                tier > *best_tier || (tier == *best_tier && active_crtcs > *best_active)
            }
        };
        if replace {
            best = Some((tier, active_crtcs, candidate));
        }
    }
    best.map(|(_, _, chosen)| chosen)
}

fn auto_select_physical_card(only_crtc: u32, helper: &Option<String>) -> Option<String> {
    let entries = std::fs::read_dir("/dev/dri").ok()?;
    let mut cards: Vec<(u32, String)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_str()?;
            let idx: u32 = s.strip_prefix("card")?.parse().ok()?;
            Some((idx, e.path().to_string_lossy().into_owned()))
        })
        .collect();
    cards.sort_by_key(|(idx, _)| *idx);
    pick_preferred_card(cards.into_iter().map(|(_, path)| path), |path| {
        let cfg = Config {
            device_path: Some(path.clone()),
            crtc_id: only_crtc,
            helper_path: helper.clone(),
            debug: false,
        };
        let mut tap = DrmTap::open(Some(cfg)).ok()?;
        let driver = tap.gpu_driver();
        let listed = tap.list_displays().ok()?;
        let mut active_crtcs = std::collections::BTreeSet::new();
        for d in listed {
            if d.active && d.crtc_id != 0 && (only_crtc == 0 || d.crtc_id == only_crtc) {
                active_crtcs.insert(d.crtc_id);
            }
        }
        Some((active_crtcs.len(), driver))
    })
}

impl Capturer {
    pub fn open(
        device: Option<String>,
        crtc_id: u32,
        helper: Option<String>,
        seat: Option<&str>,
    ) -> Result<Self> {
        let resolved_device = match device {
            Some(dev) => Some(dev),
            None if matches!(seat, None | Some("seat0")) => auto_select_physical_card(crtc_id, &helper),
            None => None,
        };
        let mut s = Self {
            device: resolved_device,
            helper,
            only_crtc: crtc_id,
            retry_hotplug: false,
            heads: Vec::new(),
            primary: 0,
            cursor_ok: false,
            gpu_driver: None,
            monitors: Vec::new(),
            layout: None,
            motion: MotionTracker::default(),
        };
        s.open_heads()?;
        Ok(s)
    }

    fn open_tap(&self, crtc_id: u32) -> Result<DrmTap> {
        let cfg = Config {
            device_path: self.device.clone(),
            crtc_id,
            helper_path: self.helper.clone(),
            debug: false,
        };
        DrmTap::open(Some(cfg)).map_err(|e| anyhow!("drmtap_open(crtc {crtc_id}): {e}"))
    }

    fn open_heads(&mut self) -> Result<()> {
        let mut probe = self.open_tap(self.only_crtc)?;
        self.gpu_driver = probe.gpu_driver();
        let listed = probe.list_displays().map_err(|e| anyhow!("list_displays: {e}"))?;
        drop(probe);

        let mut heads = Vec::new();
        for d in listed {
            if !d.active || d.crtc_id == 0 {
                continue;
            }
            if self.only_crtc != 0 && d.crtc_id != self.only_crtc {
                continue;
            }
            let mut tap = match self.open_tap(d.crtc_id) {
                Ok(t) => t,
                Err(e) => {
                    log::warn!("{}: {e:#}; skipping this display", d.name);
                    continue;
                }
            };
            match tap.grab_mapped() {
                Ok(frame) => log::info!(
                    "{}: {}x{} stride={} fourcc={:#x} modifier={:#x}",
                    d.name,
                    frame.width(),
                    frame.height(),
                    frame.stride(),
                    frame.format(),
                    frame.modifier()
                ),
                Err(e) => log::warn!("{}: pre-warm grab failed (will retry per request): {e}", d.name),
            }
            heads.push(Head {
                tap,
                hotspots: hotspot::Calibration::default(),
                info: DisplayInfo {
                    name: d.name,
                    crtc_id: d.crtc_id,
                    connector_id: d.connector_id,
                    x: d.x,
                    y: d.y,
                    width: d.width,
                    height: d.height,
                    refresh_hz: d.refresh_hz,
                    active: d.active,
                    primary: false,
                    desktop: None,
                    scale: 1.0,
                },
            });
        }
        if heads.is_empty() {
            bail!("no active display");
        }
        for h in &mut heads {
            let _ = h.tap.displays_changed();
        }
        self.heads = heads;
        self.cursor_ok = self.heads.iter_mut().any(|h| h.tap.get_cursor().is_ok());
        let monitors = std::mem::take(&mut self.monitors);
        if monitors.is_empty() {
            self.apply_default();
        } else if let Err(e) = self.set_layout(monitors) {
            log::warn!("layout no longer fits the displays ({e:#}); back to the single-display default until `cua layout` runs again");
            self.apply_default();
        }
        Ok(())
    }

    fn apply_default(&mut self) {
        for (i, h) in self.heads.iter_mut().enumerate() {
            h.info.scale = 1.0;
            h.info.primary = i == 0;
            h.info.desktop =
                (i == 0).then_some(Rect { x: 0, y: 0, width: h.info.width, height: h.info.height });
        }
        self.primary = 0;
        self.monitors.clear();
        self.layout = None;
        self.reset_motion();
        if self.heads.len() > 1 {
            log::info!(
                "{} active displays, no layout: capturing {} only; push the compositor layout with `cua layout`",
                self.heads.len(),
                self.heads[0].info.name
            );
        }
    }

    pub fn set_layout(&mut self, monitors: Vec<LayoutMonitor>) -> Result<Rect> {
        if monitors.is_empty() {
            self.apply_default();
            return self.desktop_rect();
        }
        let modes: Vec<HeadMode> = self
            .heads
            .iter()
            .map(|h| HeadMode { name: h.info.name.clone(), width: h.info.width, height: h.info.height })
            .collect();
        let plan = plan_layout(&modes, &monitors)?;
        for (i, (h, place)) in self.heads.iter_mut().zip(plan.placement).enumerate() {
            h.info.desktop = place;
            h.info.primary = i == plan.primary;
            h.info.scale = match place {
                Some(r) if r.width > 0 => h.info.width as f32 / r.width as f32,
                _ => 1.0,
            };
        }
        self.primary = plan.primary;
        self.monitors = monitors;
        self.layout = Some(LAYOUT_COMPOSITOR.to_string());
        self.reset_motion();
        let desktop = self.desktop_rect()?;
        log::info!(
            "layout: desktop {}x{} at ({},{}); {}",
            desktop.width,
            desktop.height,
            desktop.x,
            desktop.y,
            self.heads
                .iter()
                .map(|h| match h.info.desktop {
                    Some(r) => format!(
                        "{} at ({},{}) {}x{} x{:.3}",
                        h.info.name, r.x, r.y, r.width, r.height, h.info.scale
                    ),
                    None => format!("{} unplaced", h.info.name),
                })
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok(desktop)
    }

    pub fn layout(&self) -> Option<String> {
        self.layout.clone()
    }

    pub fn track_motion(&mut self, motion: MotionTracker) {
        self.motion = motion;
        self.reset_motion();
    }

    fn reset_motion(&mut self) {
        let complete = self.heads.iter().all(|h| h.info.desktop.is_some());
        let desktop = if complete { self.desktop_rect().ok() } else { None };
        self.invalidate_hotspots(desktop);
    }

    fn invalidate_hotspots(&mut self, desktop: Option<Rect>) {
        self.motion.reset(desktop);
        for h in &mut self.heads {
            h.hotspots = hotspot::Calibration::default();
        }
    }

    pub fn calibration_pending(&self) -> bool {
        self.motion.latest().is_some_and(|m| m.at.elapsed() <= hotspot::MAX_AGE)
    }

    pub fn check_hotplug(&mut self) -> Result<bool> {
        let changed = self.heads.get_mut(self.primary).map(|h| h.tap.displays_changed()).unwrap_or(false);
        if !changed && !self.retry_hotplug {
            return Ok(false);
        }
        log::info!("display topology changed, re-enumerating");
        self.invalidate_hotspots(None);
        self.retry_hotplug = true;
        self.open_heads()?;
        self.retry_hotplug = false;
        Ok(true)
    }

    pub fn gpu_driver(&self) -> Option<String> {
        self.gpu_driver.clone()
    }

    pub fn cursor_supported(&self) -> bool {
        self.cursor_ok
    }

    pub fn displays(&mut self) -> Result<Vec<DisplayInfo>> {
        Ok(self.heads.iter().map(|h| h.info.clone()).collect())
    }

    pub fn desktop_rect(&mut self) -> Result<Rect> {
        union(self.heads.iter().filter_map(|h| h.info.desktop)).ok_or_else(|| anyhow!("no placed display"))
    }

    pub fn cursor(&mut self) -> Result<CursorInfo> {
        let mut hidden = None;
        let primary = self.primary;
        for (i, h) in self.heads.iter_mut().enumerate() {
            let Some(d) = h.info.desktop else { continue };
            let (_, cursor) = h.read_cursor(&self.motion)?;
            let info = to_desktop(&cursor, &d, h.info.width, h.info.height);
            if info.visible {
                return Ok(info);
            }
            if hidden.is_none() || i == primary {
                hidden = Some(info);
            }
        }
        hidden.ok_or_else(|| anyhow!("no placed display"))
    }

    pub fn grab(&mut self, with_cursor: bool, region: Option<Rect>) -> Result<Shot> {
        let t0 = Instant::now();
        let desktop = self.desktop_rect()?;
        let region = match region {
            Some(r) => intersect(r, desktop).ok_or_else(|| anyhow!("region outside the desktop"))?,
            None => desktop,
        };
        let mut out = RgbaImage::new(region.width, region.height);
        let mut cursor: Option<CursorInfo> = None;
        let mut hidden: Option<CursorInfo> = None;
        for h in &mut self.heads {
            let Some(d) = h.info.desktop else { continue };
            let Some(inter) = intersect(region, d) else {
                continue;
            };
            let (w, hgt) = (h.info.width, h.info.height);
            let fx = w as f64 / d.width as f64;
            let fy = hgt as f64 / d.height as f64;
            let nx0 = (((inter.x - d.x) as f64) * fx).floor().max(0.0) as u32;
            let ny0 = (((inter.y - d.y) as f64) * fy).floor().max(0.0) as u32;
            let nx1 = (((inter.x - d.x) as f64 + inter.width as f64) * fx).ceil().min(w as f64) as u32;
            let ny1 = (((inter.y - d.y) as f64 + inter.height as f64) * fy).ceil().min(hgt as f64) as u32;
            if nx1 <= nx0 || ny1 <= ny0 {
                continue;
            }
            let native = Rect { x: nx0 as i32, y: ny0 as i32, width: nx1 - nx0, height: ny1 - ny0 };
            let dest = Rect { x: inter.x - region.x, y: inter.y - region.y, ..inter };
            let mut temp = (native.width != dest.width || native.height != dest.height)
                .then(|| RgbaImage::new(native.width, native.height));
            let (img, x, y) = match &mut temp {
                Some(img) => (img, 0, 0),
                None => (&mut out, dest.x as u32, dest.y as u32),
            };
            grab_native(&mut h.tap, &h.info.name, native, img, (x, y))?;
            if with_cursor {
                match h.read_cursor(&self.motion) {
                    Ok((c, info)) => {
                        if c.visible() {
                            if let Some(px) = c.pixels() {
                                let mut view = img.sub_image(x, y, native.width, native.height);
                                composite_cursor(&mut *view, &native, &info, px);
                            }
                            cursor = Some(to_desktop(&info, &d, w, hgt));
                        } else if hidden.is_none() {
                            hidden = Some(to_desktop(&info, &d, w, hgt));
                        }
                    }
                    Err(e) => log::debug!("{}: cursor unavailable this frame: {e}", h.info.name),
                }
            }
            if let Some(img) = temp {
                resize_into(&img, &mut out, dest)?;
            }
        }
        Ok(Shot {
            rgba: out,
            origin: (region.x, region.y),
            cursor: cursor.or(hidden),
            grab_ms: t0.elapsed().as_secs_f32() * 1000.0,
        })
    }

    pub fn export(&mut self) -> Result<(libdrmtap::ExportedFrame, Option<String>, Rect)> {
        let head = self.heads.get_mut(self.primary).ok_or_else(|| anyhow!("no display"))?;
        let region = head.info.desktop.ok_or_else(|| anyhow!("primary head is not placed"))?;
        let frame = head.tap.export().map_err(|e| anyhow!("export({}): {e}", head.info.name))?;
        if (frame.desc.width, frame.desc.height) != (head.info.width, head.info.height) {
            bail!("primary scanout changed size during export");
        }
        Ok((frame, head.tap.render_node(), region))
    }

    pub fn screenshot(
        &mut self,
        with_cursor: bool,
        region: Option<Rect>,
        max_side: Option<u32>,
        format: ImageFormat,
        quality: Option<u8>,
    ) -> Result<(ScreenshotInfo, Vec<u8>)> {
        finish(self.grab(with_cursor, region)?, max_side, format, quality)
    }
}

fn grab_native(tap: &mut DrmTap, name: &str, rect: Rect, img: &mut RgbaImage, at: (u32, u32)) -> Result<()> {
    let frame = tap.grab_mapped().map_err(|e| anyhow!("grab_mapped({name}): {e}"))?;
    let (fw, fh, stride) = (frame.width(), frame.height(), frame.stride() as usize);
    let data = frame.data().ok_or_else(|| anyhow!("grab_mapped returned no mapped data"))?;
    let swap_rb = match frame.format() {
        FOURCC_XR24 | FOURCC_AR24 => true,
        FOURCC_XB24 | FOURCC_AB24 => false,
        other => bail!("unsupported scanout fourcc {other:#x}"),
    };
    if clamp_rect(rect, fw, fh) != Some(rect) || stride < fw as usize * 4 {
        bail!("invalid or changed scanout geometry on {name}");
    }
    blit(data, stride, rect, swap_rb, img, at);
    Ok(())
}

fn blit(data: &[u8], stride: usize, rect: Rect, swap: bool, dest: &mut RgbaImage, (x, y): (u32, u32)) {
    let row_bytes = rect.width as usize * 4;
    let pitch = dest.width() as usize * 4;
    let out = dest.as_mut();
    let red = if swap { 2 } else { 0 };
    for row in 0..rect.height as usize {
        let i = (rect.y as usize + row) * stride + rect.x as usize * 4;
        let j = (y as usize + row) * pitch + x as usize * 4;
        let src = data[i..i + row_bytes].chunks_exact(4);
        let dst = out[j..j + row_bytes].chunks_exact_mut(4);
        for (d, s) in dst.zip(src) {
            d.copy_from_slice(&[s[red], s[1], s[2 - red], 255]);
        }
    }
}

fn cursor_info(c: &libdrmtap::Cursor) -> CursorInfo {
    CursorInfo {
        visible: c.visible(),
        x: c.x(),
        y: c.y(),
        hot_x: c.hot_x().max(0),
        hot_y: c.hot_y().max(0),
        width: c.width(),
        height: c.height(),
    }
}

fn to_desktop(c: &CursorInfo, d: &Rect, scan_w: u32, scan_h: u32) -> CursorInfo {
    let fx = d.width as f64 / scan_w.max(1) as f64;
    let fy = d.height as f64 / scan_h.max(1) as f64;
    let sx = |v: i32| (v as f64 * fx).round() as i32;
    let sy = |v: i32| (v as f64 * fy).round() as i32;
    CursorInfo {
        visible: c.visible,
        x: d.x + sx(c.x),
        y: d.y + sy(c.y),
        hot_x: sx(c.x.saturating_add(c.hot_x)) - sx(c.x),
        hot_y: sy(c.y.saturating_add(c.hot_y)) - sy(c.y),
        width: ((c.width as f64 * fx).round() as u32).max(1),
        height: ((c.height as f64 * fy).round() as u32).max(1),
    }
}

pub struct HeadMode {
    pub name: String,
    pub width: u32,
    pub height: u32,
}

pub struct Plan {
    pub primary: usize,
    pub placement: Vec<Option<Rect>>,
}

pub fn plan_layout(heads: &[HeadMode], monitors: &[LayoutMonitor]) -> Result<Plan> {
    if heads.is_empty() {
        bail!("no active display");
    }
    let mut pair: Vec<Option<usize>> = vec![None; heads.len()];
    let mut used = vec![false; monitors.len()];
    for (hi, h) in heads.iter().enumerate() {
        let key = connector_key(&h.name);
        if let Some(mi) = monitors.iter().position(|m| connector_key(&m.connector) == key) {
            pair[hi] = Some(mi);
            used[mi] = true;
        }
    }
    let free_heads: Vec<usize> = (0..heads.len()).filter(|&i| pair[i].is_none()).collect();
    let free_mons: Vec<usize> = (0..monitors.len()).filter(|&i| !used[i]).collect();
    if free_heads.len() == 1 && free_mons.len() == 1 {
        log::info!(
            "pairing display {} with layout monitor {} by elimination",
            heads[free_heads[0]].name,
            monitors[free_mons[0]].connector
        );
        pair[free_heads[0]] = Some(free_mons[0]);
        used[free_mons[0]] = true;
    }
    for (mi, m) in monitors.iter().enumerate() {
        if !used[mi] {
            log::warn!("layout monitor {} matches no active display; ignored", m.connector);
        }
    }
    if pair.iter().all(|p| p.is_none()) {
        bail!(
            "no layout monitor matches a display (displays: {}; layout: {})",
            heads.iter().map(|h| h.name.as_str()).collect::<Vec<_>>().join(", "),
            monitors.iter().map(|m| m.connector.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    for (hi, p) in pair.iter().enumerate() {
        let Some(mi) = p else { continue };
        let (h, m) = (&heads[hi], &monitors[*mi]);
        if m.width == 0 || m.height == 0 {
            bail!("layout monitor {} has an empty rectangle", m.connector);
        }
        let head_aspect = h.width as f64 / h.height as f64;
        let mon_aspect = m.width as f64 / m.height as f64;
        if (head_aspect / mon_aspect - 1.0).abs() > 0.02 {
            bail!(
                "{} is rotated or transformed in the layout ({}x{} logical for a {}x{} mode); not supported yet",
                h.name, m.width, m.height, h.width, h.height
            );
        }
    }
    let primary = (0..heads.len())
        .find(|&hi| pair[hi].map(|mi| monitors[mi].primary).unwrap_or(false))
        .or_else(|| (0..heads.len()).find(|&hi| pair[hi].is_some()))
        .expect("a matched head exists");
    let pm = &monitors[pair[primary].unwrap()];
    let k = heads[primary].width as f64 / pm.width as f64;
    let placement = pair
        .iter()
        .enumerate()
        .map(|(hi, p)| {
            p.map(|mi| {
                let m = &monitors[mi];
                let r = |v: i64| (v as f64 * k).round() as i64;
                if hi == primary {
                    Rect {
                        x: r(m.x as i64) as i32,
                        y: r(m.y as i64) as i32,
                        width: heads[hi].width,
                        height: heads[hi].height,
                    }
                } else {
                    Rect {
                        x: r(m.x as i64) as i32,
                        y: r(m.y as i64) as i32,
                        width: r(m.width as i64).max(1) as u32,
                        height: r(m.height as i64).max(1) as u32,
                    }
                }
            })
        })
        .collect();
    Ok(Plan { primary, placement })
}

pub fn connector_key(name: &str) -> String {
    let n = name.trim().to_ascii_uppercase();
    match n.strip_prefix("HDMI-A-") {
        Some(rest) => format!("HDMI-{rest}"),
        None => n,
    }
}

fn union(rects: impl Iterator<Item = Rect>) -> Option<Rect> {
    let mut acc: Option<(i64, i64, i64, i64)> = None;
    for r in rects {
        let (x0, y0, x1, y1) =
            (r.x as i64, r.y as i64, r.x as i64 + r.width as i64, r.y as i64 + r.height as i64);
        acc = Some(match acc {
            None => (x0, y0, x1, y1),
            Some((a, b, c, d)) => (a.min(x0), b.min(y0), c.max(x1), d.max(y1)),
        });
    }
    acc.filter(|(x0, y0, x1, y1)| x1 > x0 && y1 > y0).map(|(x0, y0, x1, y1)| Rect {
        x: x0 as i32,
        y: y0 as i32,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    })
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x) as i64;
    let y0 = a.y.max(b.y) as i64;
    let x1 = (a.x as i64 + a.width as i64).min(b.x as i64 + b.width as i64);
    let y1 = (a.y as i64 + a.height as i64).min(b.y as i64 + b.height as i64);
    (x1 > x0 && y1 > y0).then(|| Rect {
        x: x0 as i32,
        y: y0 as i32,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(name: &str, w: u32, h: u32) -> HeadMode {
        HeadMode { name: name.into(), width: w, height: h }
    }

    fn mon(c: &str, x: i32, y: i32, w: u32, h: u32, primary: bool) -> LayoutMonitor {
        LayoutMonitor { connector: c.into(), x, y, width: w, height: h, primary }
    }

    #[test]
    fn two_scales_primary_is_one_to_one() {
        let heads = [head("HDMI-A-1", 3840, 2160), head("DP-2", 3840, 2160)];
        let mons = [mon("DP-2", 0, 0, 3072, 1728, true), mon("HDMI-1", 3072, 0, 2304, 1296, false)];
        let p = plan_layout(&heads, &mons).unwrap();
        assert_eq!(p.primary, 1);
        assert_eq!(p.placement[1], Some(Rect { x: 0, y: 0, width: 3840, height: 2160 }));
        assert_eq!(p.placement[0], Some(Rect { x: 3840, y: 0, width: 2880, height: 1620 }));
    }

    #[test]
    fn uniform_scale_of_the_layout_is_irrelevant() {
        let heads = [head("HDMI-A-1", 3840, 2160), head("DP-2", 3840, 2160)];
        let mons = [mon("DP-2", 0, 0, 6144, 3456, true), mon("HDMI-1", 6144, 0, 4608, 2592, false)];
        let p = plan_layout(&heads, &mons).unwrap();
        assert_eq!(p.placement[0], Some(Rect { x: 3840, y: 0, width: 2880, height: 1620 }));
    }

    #[test]
    fn single_display_is_identity() {
        let heads = [head("eDP-1", 2560, 1600)];
        let p = plan_layout(&heads, &[mon("eDP-1", 0, 0, 1280, 800, true)]).unwrap();
        assert_eq!(p.placement[0], Some(Rect { x: 0, y: 0, width: 2560, height: 1600 }));
    }

    #[test]
    fn no_primary_flag_takes_the_first_matched() {
        let heads = [head("DP-1", 1920, 1080), head("DP-2", 1920, 1080)];
        let mons = [mon("DP-2", 1920, 0, 1920, 1080, false), mon("DP-1", 0, 0, 1920, 1080, false)];
        let p = plan_layout(&heads, &mons).unwrap();
        assert_eq!(p.primary, 0);
        assert_eq!(p.placement[1], Some(Rect { x: 1920, y: 0, width: 1920, height: 1080 }));
    }

    #[test]
    fn leftover_pair_matches_by_elimination() {
        let heads = [head("DP-2", 3840, 2160), head("HDMI-A-1", 3840, 2160)];
        let mons = [mon("DP-2", 0, 0, 3840, 2160, true), mon("HDMI-0", 3840, 0, 3840, 2160, false)];
        let p = plan_layout(&heads, &mons).unwrap();
        assert_eq!(p.placement[1], Some(Rect { x: 3840, y: 0, width: 3840, height: 2160 }));
    }

    #[test]
    fn unmentioned_head_stays_unplaced_and_unknown_monitor_is_ignored() {
        let heads = [head("DP-1", 1920, 1080), head("DP-2", 1920, 1080), head("DP-3", 1920, 1080)];
        let mons = [mon("DP-1", 0, 0, 1920, 1080, true), mon("VGA-1", 1920, 0, 1024, 768, false)];
        let p = plan_layout(&heads, &mons).unwrap();
        assert_eq!(p.placement[1], None);
        assert_eq!(p.placement[2], None);
    }

    #[test]
    fn rotated_display_is_refused() {
        let heads = [head("DP-1", 3840, 2160)];
        assert!(plan_layout(&heads, &[mon("DP-1", 0, 0, 1080, 1920, true)]).is_err());
    }

    #[test]
    fn nothing_matches_is_an_error() {
        let heads = [head("DP-1", 1920, 1080), head("DP-2", 1920, 1080)];
        let mons = [mon("HDMI-1", 0, 0, 1920, 1080, true), mon("HDMI-2", 1920, 0, 1920, 1080, false)];
        assert!(plan_layout(&heads, &mons).is_err());
    }

    #[test]
    fn single_head_takes_the_single_monitor_whatever_its_name() {
        let heads = [head("DP-1", 1920, 1080)];
        let p = plan_layout(&heads, &[mon("HDMI-1", 0, 0, 960, 540, true)]).unwrap();
        assert_eq!(p.placement[0], Some(Rect { x: 0, y: 0, width: 1920, height: 1080 }));
    }

    #[test]
    fn connector_keys() {
        assert_eq!(connector_key("HDMI-A-1"), "HDMI-1");
        assert_eq!(connector_key("hdmi-1"), "HDMI-1");
        assert_eq!(connector_key("DP-2"), "DP-2");
        assert_eq!(connector_key("eDP-1"), "EDP-1");
        assert_eq!(connector_key("HDMI-B-2"), "HDMI-B-2");
    }

    #[test]
    fn cursor_moves_into_desktop_space() {
        let d = Rect { x: 3840, y: 0, width: 2880, height: 1620 };
        let c = CursorInfo { visible: true, x: 3280, y: 1440, hot_x: 4, hot_y: 8, width: 32, height: 32 };
        let t = to_desktop(&c, &d, 3840, 2160);
        assert_eq!((t.x, t.y), (3840 + 2460, 1080));
        assert_eq!((t.hot_x, t.hot_y, t.width), (3, 6, 24));
    }

    #[test]
    fn fractional_scale_rounds_the_hotspot_position_once() {
        let d = Rect { x: -100, y: -50, width: 100, height: 100 };
        let c = CursorInfo { visible: true, x: 1, y: 1, hot_x: 1, hot_y: 1, width: 32, height: 32 };
        let t = to_desktop(&c, &d, 200, 200);
        assert_eq!((t.x + t.hot_x, t.y + t.hot_y), (-99, -49));
    }

    #[test]
    fn union_and_intersect() {
        let a = Rect { x: 0, y: 0, width: 3840, height: 2160 };
        let b = Rect { x: 3840, y: 0, width: 2880, height: 1620 };
        assert_eq!(union([a, b].into_iter()), Some(Rect { x: 0, y: 0, width: 6720, height: 2160 }));
        assert_eq!(intersect(a, b), None);
        let r = Rect { x: 3000, y: 100, width: 2000, height: 100 };
        assert_eq!(intersect(r, a), Some(Rect { x: 3000, y: 100, width: 840, height: 100 }));
        assert_eq!(intersect(r, b), Some(Rect { x: 3840, y: 100, width: 1160, height: 100 }));
    }

    #[test]
    fn resample_exact_size() {
        let src = RgbaImage::from_pixel(100, 50, image::Rgba([10, 20, 30, 255]));
        let mut out = RgbaImage::new(80, 48);
        resize_into(&src, &mut out, Rect { x: 2, y: 3, width: 75, height: 38 }).unwrap();
        for (x, y, p) in out.enumerate_pixels() {
            let inside = (2..77).contains(&x) && (3..41).contains(&y);
            assert_eq!(p.0, if inside { [10, 20, 30, 255] } else { [0; 4] });
        }
    }

    #[test]
    fn padded_scanouts_write_only_their_own_columns() {
        let src: Vec<_> = (0..40).collect();
        let rect = Rect { x: 1, y: 0, width: 2, height: 2 };
        let mut out = RgbaImage::new(4, 3);
        blit(&src, 20, rect, false, &mut out, (2, 1));
        blit(&src, 20, rect, true, &mut out, (0, 0));
        assert_eq!(out.get_pixel(0, 0).0, [6, 5, 4, 255]);
        assert_eq!(out.get_pixel(1, 1).0, [30, 29, 28, 255]);
        assert_eq!(out.get_pixel(2, 1).0, [4, 5, 6, 255]);
        assert_eq!(out.get_pixel(3, 2).0, [28, 29, 30, 255]);
        assert_eq!(out.get_pixel(2, 0).0, [0; 4]);
    }

    #[test]
    fn default_card_selection_prefers_active_physical_gpu_over_vkms() {
        let cards = vec![
            ("/dev/dri/card0", Some((1usize, Some("vkms".to_string())))),
            ("/dev/dri/card1", Some((0usize, Some("nvidia-drm".to_string())))),
            ("/dev/dri/card2", Some((1usize, Some("nvidia-drm".to_string())))),
        ];
        let chosen = pick_preferred_card(0..cards.len(), |&i| cards[i].1.clone());
        assert_eq!(cards[chosen.unwrap()].0, "/dev/dri/card2");

        let multi = vec![
            ("/dev/dri/card0", Some((1usize, Some("i915".to_string())))),
            ("/dev/dri/card1", Some((3usize, Some("nvidia-drm".to_string())))),
        ];
        assert_eq!(
            multi[pick_preferred_card(0..multi.len(), |&i| multi[i].1.clone()).unwrap()].0,
            "/dev/dri/card1"
        );

        let tied = vec![
            ("/dev/dri/card0", Some((2usize, Some("amdgpu".to_string())))),
            ("/dev/dri/card1", Some((2usize, Some("nvidia-drm".to_string())))),
        ];
        assert_eq!(
            tied[pick_preferred_card(0..tied.len(), |&i| tied[i].1.clone()).unwrap()].0,
            "/dev/dri/card0"
        );

        let unknown_vs_phys = vec![
            ("/dev/dri/card0", Some((2usize, None))),
            ("/dev/dri/card1", Some((1usize, Some("amdgpu".to_string())))),
        ];
        assert_eq!(
            unknown_vs_phys
                [pick_preferred_card(0..unknown_vs_phys.len(), |&i| unknown_vs_phys[i].1.clone()).unwrap()]
            .0,
            "/dev/dri/card1"
        );
        let unknown_vs_vkms = vec![
            ("/dev/dri/card0", Some((1usize, Some("vkms".to_string())))),
            ("/dev/dri/card1", Some((1usize, None))),
        ];
        assert_eq!(
            unknown_vs_vkms
                [pick_preferred_card(0..unknown_vs_vkms.len(), |&i| unknown_vs_vkms[i].1.clone()).unwrap()]
            .0,
            "/dev/dri/card1"
        );

        let vkms_only = vec![
            ("/dev/dri/card0", Some((1usize, Some("vkms".to_string())))),
            ("/dev/dri/card1", Some((0usize, Some("i915".to_string())))),
        ];
        let fallback = pick_preferred_card(0..vkms_only.len(), |&i| vkms_only[i].1.clone());
        assert_eq!(vkms_only[fallback.unwrap()].0, "/dev/dri/card0");
    }
}
