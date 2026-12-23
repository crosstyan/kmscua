//! The compositor's monitor layout, read from Sway IPC or Mutter D-Bus.
//!
//! DRM reports each CRTC's mode. The compositor knows where the monitors
//! sit relative to each other and their scale. Send logical rectangles to
//! cuad, which scales the layout so the primary display is 1:1.

use std::collections::HashMap;
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use kmscua_proto::{Client, LayoutMonitor, Rect, Request, Status};
use serde::Deserialize;
use zbus::zvariant::{OwnedValue, Type};

/// Use the caller's Sway socket when specified. If that lookup fails,
/// reporting the error avoids taking a layout from a different session.
pub async fn query() -> Result<Vec<LayoutMonitor>> {
    if std::env::var_os("SWAYSOCK").is_some_and(|s| !s.is_empty()) {
        tokio::task::spawn_blocking(query_sway).await?
    } else {
        query_mutter().await
    }
}

fn query_sway() -> Result<Vec<LayoutMonitor>> {
    let output = Command::new("swaymsg")
        .args(["-rt", "get_outputs"])
        .output()
        .context("run swaymsg -rt get_outputs (SWAYSOCK is set)")?;
    if !output.status.success() {
        bail!(
            "swaymsg -rt get_outputs failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    sway_layout(&output.stdout)
}

fn sway_layout(json: &[u8]) -> Result<Vec<LayoutMonitor>> {
    #[derive(Deserialize)]
    struct Output {
        name: String,
        active: bool,
        #[serde(default)]
        non_desktop: bool,
        rect: Option<Rect>,
        transform: Option<String>,
    }

    let outputs: Vec<Output> = serde_json::from_slice(json).context("decode swaymsg get_outputs")?;
    let mut monitors = Vec::new();
    for output in outputs.into_iter().filter(|o| o.active && !o.non_desktop) {
        let connector = output.name;
        if output.transform.as_deref().is_some_and(|t| t != "normal") {
            bail!("{connector} is rotated or flipped, which cuad does not support");
        }
        // Sway's rect is already in logical pixels, including fractional scaling.
        let rect = output.rect.ok_or_else(|| anyhow!("{connector} has no Sway rectangle"))?;
        if rect.width == 0 || rect.height == 0 || connector.is_empty() {
            bail!("invalid active Sway output {connector:?} with rectangle {rect:?}");
        }
        monitors.push(LayoutMonitor {
            connector,
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            primary: false,
        });
    }
    // Sway's primary field is always false. Focus can change between calls,
    // so prefer the logical origin and break ties by connector name.
    let (primary, _) = monitors
        .iter()
        .enumerate()
        .min_by_key(|(_, m)| ((m.x, m.y) != (0, 0), m.connector.as_str()))
        .ok_or_else(|| anyhow!("Sway reports no active desktop outputs"))?;
    monitors[primary].primary = true;
    Ok(monitors)
}

// org.gnome.Mutter.DisplayConfig.GetCurrentState:
//   (u serial,
//    a((ssss) a(siiddada{sv}) a{sv}) monitors,
//    a(iiduba(ssss)a{sv})           logical_monitors,
//    a{sv}                          properties)
// The structs mirror the wire shape field for field, so some fields are
// decoded and never read.

/// connector, vendor, product, serial
#[derive(Deserialize, Type)]
#[allow(dead_code)]
struct MonitorSpec(String, String, String, String);

/// id, width, height, refresh, preferred scale, supported scales, properties
#[derive(Deserialize, Type)]
#[allow(dead_code)]
struct Mode(String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);

#[derive(Deserialize, Type)]
#[allow(dead_code)]
struct Monitor(MonitorSpec, Vec<Mode>, HashMap<String, OwnedValue>);

/// x, y, scale, transform, primary, monitors (several when mirrored), properties
#[derive(Deserialize, Type)]
#[allow(dead_code)]
struct LogicalMonitor(i32, i32, f64, u32, bool, Vec<MonitorSpec>, HashMap<String, OwnedValue>);

type State = (u32, Vec<Monitor>, Vec<LogicalMonitor>, HashMap<String, OwnedValue>);

/// The layout as Mutter (GNOME Shell) sees it, in logical pixels.
pub async fn query_mutter() -> Result<Vec<LayoutMonitor>> {
    let env = crate::session::hydrate();
    crate::session::apply(&env);
    let conn = zbus::Connection::session()
        .await
        .context("connect to the session bus (is a graphical session running for this user?)")?;
    let reply = conn
        .call_method(
            Some("org.gnome.Mutter.DisplayConfig"),
            "/org/gnome/Mutter/DisplayConfig",
            Some("org.gnome.Mutter.DisplayConfig"),
            "GetCurrentState",
            &(),
        )
        .await
        .context("org.gnome.Mutter.DisplayConfig.GetCurrentState (for Sway, set SWAYSOCK)")?;
    let (_, monitors, logical, props): State = reply.body().deserialize().context("decode GetCurrentState")?;
    // layout-mode 1 = logical (positions and sizes in logical px), 2 = physical.
    let physical = props.get("layout-mode").and_then(|v| u32::try_from(v.clone()).ok()) == Some(2);

    let mut out = Vec::new();
    for LogicalMonitor(x, y, scale, transform, primary, specs, _) in logical {
        for (i, spec) in specs.iter().enumerate() {
            let connector = spec.0.clone();
            let m = monitors
                .iter()
                .find(|m| m.0 .0 == connector)
                .ok_or_else(|| anyhow!("logical monitor names {connector}, which is not in the monitor list"))?;
            let mode = m
                .1
                .iter()
                .find(|md| md.6.get("is-current").and_then(|v| bool::try_from(v.clone()).ok()).unwrap_or(false))
                .or_else(|| m.1.first())
                .ok_or_else(|| anyhow!("{connector} has no modes"))?;
            let (mut w, mut h) = (mode.1 as f64, mode.2 as f64);
            // 1, 3, 5, 7 are 90 and 270 degrees, plain and flipped.
            if transform % 2 == 1 {
                std::mem::swap(&mut w, &mut h);
            }
            if !physical && scale > 0.0 {
                w /= scale;
                h /= scale;
            }
            // Mirrored outputs share one logical rectangle; the daemon draws
            // each into the same place.
            out.push(LayoutMonitor {
                connector,
                x,
                y,
                width: w.round().max(1.0) as u32,
                height: h.round().max(1.0) as u32,
                primary: primary && i == 0,
            });
        }
    }
    if out.is_empty() {
        bail!("Mutter reports no logical monitors (all outputs off?)");
    }
    Ok(out)
}

/// Read the layout from the compositor and push it to the daemon.
pub async fn push(c: &Client) -> Result<Status> {
    let monitors = query().await?;
    set(c, monitors).await
}

/// Push a layout; an empty one resets the daemon to its single-display default.
pub async fn set(c: &Client, monitors: Vec<LayoutMonitor>) -> Result<Status> {
    let c = c.clone();
    tokio::task::spawn_blocking(move || c.call(&Request::SetLayout { monitors })?.data::<Status>()).await?
}

/// One line per display, for humans.
pub fn describe(s: &Status) -> String {
    let mut lines = vec![format!(
        "desktop {}x{} at ({},{}), layout {}",
        s.desktop.width,
        s.desktop.height,
        s.desktop.x,
        s.desktop.y,
        s.layout.as_deref().unwrap_or("none (single-display default)")
    )];
    for d in &s.displays {
        lines.push(match d.desktop {
            Some(r) => format!(
                "  {:<10} {}x{}@{}  -> desktop ({},{}) {}x{}  scale {:.3}",
                d.name, d.width, d.height, d.refresh_hz, r.x, r.y, r.width, r.height, d.scale
            ),
            None => format!("  {:<10} {}x{}@{}  -> not placed", d.name, d.width, d.height, d.refresh_hz),
        });
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sway_uses_logical_rectangles_and_prefers_origin_over_focus() {
        let layout = sway_layout(br#"[
            {"name":"off","active":false},
            {"name":"VR","active":true,"non_desktop":true},
            {"name":"DP-1","active":true,"focused":true,"scale":1.5,
             "current_mode":{"width":3840,"height":2160},
             "rect":{"x":-2560,"y":-200,"width":2560,"height":1440}},
            {"name":"HDMI-A-1","active":true,"primary":false,"transform":"normal",
             "rect":{"x":0,"y":0,"width":1920,"height":1080}}
        ]"#).unwrap();
        assert_eq!(layout.len(), 2);
        let left = &layout[0];
        assert_eq!((left.x, left.y, left.width, left.height), (-2560, -200, 2560, 1440));
        assert!(!left.primary);
        assert_eq!(layout[1].connector, "HDMI-A-1");
        assert!(layout[1].primary);
    }

    #[test]
    fn sway_chooses_a_stable_primary_without_an_output_at_the_origin() {
        let layout = sway_layout(br#"[
            {"name":"DP-2","active":true,"rect":{"x":10,"y":20,"width":800,"height":600}},
            {"name":"DP-1","active":true,"rect":{"x":810,"y":20,"width":800,"height":600}}
        ]"#).unwrap();
        assert!(!layout[0].primary);
        assert!(layout[1].primary);
    }

    #[test]
    fn sway_rejects_unusable_layouts_instead_of_resetting_the_daemon() {
        for json in [
            r#"[]"#,
            r#"[{"name":"off","active":false}]"#,
            r#"[{"name":"DP-1","active":true}]"#,
            r#"[{"name":"DP-1","active":true,"rect":{"x":0,"y":0,"width":0,"height":600}}]"#,
            r#"[{"name":"DP-1","active":true,"transform":"flipped","rect":{"x":0,"y":0,"width":800,"height":600}}]"#,
        ] {
            assert!(sway_layout(json.as_bytes()).is_err(), "{json}");
        }
    }
}
