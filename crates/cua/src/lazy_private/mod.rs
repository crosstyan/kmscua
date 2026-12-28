mod child;
mod lifecycle;
pub(crate) mod paths;

#[cfg(test)]
mod tests;

use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use kmscua::{Reply, Request};
use kmscua_desktop::{
    backend::{BackendInfo, Endpoint},
    handedness::Handedness,
    Backend,
};
use serde_json::{json, Value};

#[cfg(test)]
pub use lifecycle::LazyAdmission;
pub use lifecycle::{CommittedPinObservation, LazyPrivateBackend};

const DEFAULT_SIZE: &str = "1280x720";
const MAX_MEM_LIMIT_BYTES: u64 = 1024_u64 << 30;
const DEFAULT_LAUNCH_TIMEOUT: Duration = Duration::from_secs(45);
const DEFAULT_SHUTDOWN_BUDGET: Duration = Duration::from_secs(20);

pub fn posix_shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn parse_lazy_size(raw: Option<&str>) -> Result<(String, u32, u32)> {
    let text = raw.unwrap_or(DEFAULT_SIZE);
    let mut parts = text.split(['x', 'X']);
    let (Some(w_s), Some(h_s), None) = (parts.next(), parts.next(), parts.next()) else {
        bail!("expected --size WIDTHxHEIGHT (two ASCII decimal integers)");
    };
    ensure!(
        !w_s.is_empty() && !h_s.is_empty() && w_s.bytes().chain(h_s.bytes()).all(|b| b.is_ascii_digit()),
        "expected --size WIDTHxHEIGHT (two ASCII decimal integers)"
    );
    let width: u32 = w_s.parse().context("invalid --size width")?;
    let height: u32 = h_s.parse().context("invalid --size height")?;
    ensure!(
        (160..=4096).contains(&width) && (120..=4096).contains(&height),
        "size {width}x{height} outside 160x120..4096x4096"
    );
    Ok((format!("{width}x{height}"), width, height))
}

pub fn parse_memory_cap(raw: &str, allow_zero: bool) -> Result<(String, u64)> {
    if allow_zero && raw == "0" {
        return Ok(("0".into(), 0));
    }
    let allowed =
        if allow_zero { "0 or positive integer with M or G" } else { "positive integer with M or G" };
    let Some((&unit, num)) = raw.as_bytes().split_last().filter(|(_, n)| !n.is_empty()) else {
        bail!("invalid memory limit {raw:?} (expected {allowed})");
    };
    let scale = match unit {
        b'M' => 1_u64 << 20,
        b'G' => 1_u64 << 30,
        _ => bail!("invalid memory limit {raw:?} (expected {allowed})"),
    };
    ensure!(
        matches!(num.first(), Some(b'1'..=b'9')) && num.iter().all(|b| b.is_ascii_digit()),
        "invalid memory limit {raw:?} (expected {allowed})"
    );
    let count: u64 = std::str::from_utf8(num)
        .unwrap()
        .parse()
        .with_context(|| format!("memory limit out of range: {raw:?}"))?;
    let total = count.checked_mul(scale).with_context(|| format!("memory limit out of range: {raw:?}"))?;
    ensure!(total > 0 && total <= MAX_MEM_LIMIT_BYTES, "memory limit out of range: {raw:?}");
    Ok((format!("{count}{}", char::from(unit)), total))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LazyPrivateConfig {
    pub size: String,
    pub width: u32,
    pub height: u32,
    pub xwayland: bool,
    pub tablet: bool,
    pub memory_max: Option<String>,
    pub memory_swap_max: Option<String>,
    pub launch_timeout: Duration,
    pub shutdown_budget: Duration,
    pub libdir_override: Option<std::ffi::OsString>,
}

impl LazyPrivateConfig {
    pub fn from_cli(
        size: Option<&str>,
        xwayland: bool,
        tablet: bool,
        memory_max: Option<&str>,
        memory_swap_max: Option<&str>,
    ) -> Result<Self> {
        ensure!(
            !(memory_swap_max.is_some() && memory_max.is_none()),
            "--memory-swap-max requires --memory-max"
        );
        let (norm_size, width, height) = parse_lazy_size(size)?;
        Ok(Self {
            size: norm_size,
            width,
            height,
            xwayland,
            tablet,
            memory_max: memory_max.map(|m| parse_memory_cap(m, false).map(|(s, _)| s)).transpose()?,
            memory_swap_max: memory_swap_max
                .map(|s| parse_memory_cap(s, true).map(|(v, _)| v))
                .transpose()?,
            launch_timeout: DEFAULT_LAUNCH_TIMEOUT,
            shutdown_budget: DEFAULT_SHUTDOWN_BUDGET,
            libdir_override: None,
        })
    }
}

pub(crate) fn format_failed_doctor(dir: Option<&Path>, detail: &str, buttons: Option<Handedness>) -> String {
    let info = BackendInfo::SWAY_LAZY;
    let note = match dir {
        Some(d) => format!("lazy private desktop unavailable at {}: {detail}", d.display()),
        None => format!("lazy private desktop failed to start: {detail}"),
    };
    serde_json::to_string_pretty(&json!({
        "backend": info.id,
        "tier": info.tier.as_u8(),
        "client_build": env!("KMSCUA_BUILD"),
        "private_dir": dir.and_then(|d| d.to_str()).map(Value::from).unwrap_or(Value::Null),
        "private_lazy": true,
        "daemon": null,
        "daemon_error": detail,
        "focus": null,
        "can_screenshot": false,
        "can_input": false,
        "can_pen": false,
        "can_paste_unicode": false,
        "buttons": buttons,
        "notes": [note],
    }))
    .unwrap_or_default()
}

impl Backend for LazyPrivateBackend {
    fn backend_info(&self) -> BackendInfo {
        BackendInfo::SWAY_LAZY
    }
    fn call(&self, req: &Request) -> Result<Reply> {
        self.active_session()?.desktop.call(req)
    }
    fn call_timeout(&self, req: &Request, timeout: Duration) -> Result<Reply> {
        self.active_session()?.desktop.call_timeout(req, timeout)
    }
    fn sample(&self, region: Option<kmscua::Rect>) -> Result<image::RgbaImage> {
        self.active_session()?.desktop.sample(region)
    }
    fn interrupt_active(&self) {
        self.begin_shutdown();
    }
    fn shutdown(&self) {
        self.begin_shutdown();
    }
    fn requires_layout_guard(&self) -> bool {
        true
    }
    fn supports_holds(&self) -> bool {
        false
    }
    fn supports_pen(&self) -> bool {
        self.tablet_enabled()
    }
    fn types_unicode(&self) -> bool {
        true
    }
    fn handedness(&self) -> Option<Handedness> {
        Some(Handedness::normal("private sway desktop"))
    }
    fn endpoint(&self) -> Endpoint {
        self.active_endpoint()
    }
    fn window_count(&self) -> Option<u32> {
        self.active_session().ok()?.desktop.window_count()
    }
    fn focused(&self) -> Option<Result<String>> {
        Some(self.active_session().and_then(|s| {
            s.desktop.focused().unwrap_or_else(|| Err(anyhow!("private desktop focus unavailable")))
        }))
    }

    fn doctor(&self, buttons: Option<Handedness>) -> String {
        let Some(session) = self.running_session() else {
            return self.doctor_non_running(buttons);
        };
        if let Err(msg) = self.verify_session_live(&session) {
            return format_failed_doctor(Some(&session.dir), &msg, buttons);
        }
        let base_str = session.desktop.doctor(buttons.clone());
        if let Err(msg) = self.verify_session_live(&session) {
            return format_failed_doctor(Some(&session.dir), &msg, buttons);
        }
        let Ok(mut val) = serde_json::from_str::<Value>(&base_str) else {
            return format_failed_doctor(
                Some(&session.dir),
                "failed to encode private desktop doctor report",
                buttons,
            );
        };
        let info = self.backend_info();
        if let Some(obj) = val.as_object_mut() {
            obj.insert("backend".into(), Value::String(info.id.into()));
            obj.insert("tier".into(), Value::from(info.tier.as_u8()));
            obj.insert("private_lazy".into(), Value::Bool(true));
            if obj.get("daemon").is_none_or(Value::is_null) {
                obj.remove("control_path");
                obj.remove("run_argv_prefix");
            } else {
                obj.insert("control_path".into(), Value::String(session.control_str.clone()));
                obj.insert(
                    "run_argv_prefix".into(),
                    json!([session.control_str, session.dir_str, "run", "--"]),
                );
            }
        }
        serde_json::to_string_pretty(&val).unwrap_or(base_str)
    }
}
