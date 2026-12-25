use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
#[cfg(feature = "dbus")]
use kmscua::{Client, LayoutMonitor};
use kmscua::{Request, Status};
use serde_json::Value;

use crate::{
    backend::Backend,
    handedness::{self, Handedness},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeatScope {
    /// Backend owns its own session helpers (PrivateDesktop, X11, or test mocks).
    BackendOwned,
    /// Physical seat0 cuad daemon: ambient session D-Bus (Mutter/KWin/AT-SPI) allowed.
    Seat0,
    /// Non-seat0 cuad daemon (e.g. seat-kmscua on vkms): ambient seat0 D-Bus disabled.
    Isolated { seat: String },
    /// Daemon could not be queried yet: fail closed on ambient seat0 D-Bus until resolved.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPolicy {
    pub scope: SeatScope,
    pub allow_ambient_dbus: bool,
    pub allow_sway_ipc: bool,
}

impl SessionPolicy {
    pub fn backend_owned() -> Self {
        Self { scope: SeatScope::BackendOwned, allow_ambient_dbus: false, allow_sway_ipc: false }
    }

    pub fn resolve(backend: &dyn Backend) -> Self {
        if backend.handedness().is_some() {
            return Self::backend_owned();
        }
        let status = backend.call(&Request::Status).and_then(|r| r.data::<Status>()).ok();
        Self::from_status(status.as_ref())
    }

    pub fn from_status(status: Option<&Status>) -> Self {
        Self::from_status_with_sway(status, has_env("SWAYSOCK"))
    }

    pub fn from_status_with_sway(status: Option<&Status>, has_swaysock: bool) -> Self {
        let Some(status) = status else {
            return Self {
                scope: SeatScope::Unknown,
                allow_ambient_dbus: false,
                allow_sway_ipc: has_swaysock,
            };
        };
        match effective_seat(status) {
            Some("seat0") => {
                Self { scope: SeatScope::Seat0, allow_ambient_dbus: true, allow_sway_ipc: has_swaysock }
            }
            Some(name) => Self {
                scope: SeatScope::Isolated { seat: name.to_owned() },
                allow_ambient_dbus: false,
                allow_sway_ipc: has_swaysock,
            },
            None => {
                Self { scope: SeatScope::Unknown, allow_ambient_dbus: false, allow_sway_ipc: has_swaysock }
            }
        }
    }

    pub fn seat(&self) -> Option<&str> {
        match &self.scope {
            SeatScope::BackendOwned | SeatScope::Unknown => None,
            SeatScope::Seat0 => Some("seat0"),
            SeatScope::Isolated { seat } => Some(seat.as_str()),
        }
    }

    pub fn is_isolated(&self) -> bool {
        matches!(self.scope, SeatScope::Isolated { .. })
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self.scope, SeatScope::Unknown)
    }

    pub fn can_auto_layout(&self) -> bool {
        match &self.scope {
            SeatScope::BackendOwned => false,
            SeatScope::Seat0 => true,
            SeatScope::Isolated { .. } | SeatScope::Unknown => self.allow_sway_ipc,
        }
    }

    pub async fn detect_handedness(&self, backend: &dyn Backend) -> Handedness {
        if let Some(h) = backend.handedness() {
            return h;
        }
        if !self.allow_ambient_dbus {
            if let Some(h) = handedness::from_env() {
                return h;
            }
            if self.allow_sway_ipc {
                if let Some(h) = handedness::sway() {
                    return h;
                }
            }
            let source = match &self.scope {
                SeatScope::Isolated { seat } => format!("non-seat0 daemon ({seat})"),
                SeatScope::Unknown => "daemon unreachable (seat unknown)".into(),
                _ => "non-seat0 daemon".into(),
            };
            return Handedness::normal(source);
        }
        handedness::detect().await
    }

    #[cfg(feature = "dbus")]
    pub async fn query_layout(&self) -> Result<Vec<LayoutMonitor>> {
        if self.allow_sway_ipc {
            tokio::task::spawn_blocking(crate::layout::query_sway).await?
        } else if self.allow_ambient_dbus {
            crate::layout::query_mutter().await
        } else {
            let seat = self.seat().unwrap_or("unknown");
            bail!(
                "ambient seat0 D-Bus layout is disabled for non-seat0 daemon ({seat}); set SWAYSOCK for Sway or use `cua layout --clear`"
            )
        }
    }

    #[cfg(feature = "dbus")]
    pub async fn push_layout(&self, client: &Client) -> Result<Status> {
        let monitors = self.query_layout().await?;
        crate::layout::set(client, monitors).await
    }

    /// Resolve focus when owned by the backend or governed by non-seat0 isolation.
    /// Returns `None` only when the caller may fall back to seat0 AT-SPI.
    pub fn focused_without_atspi(&self, backend: &dyn Backend) -> Option<Result<String>> {
        if let Some(res) = backend.focused() {
            return Some(res);
        }
        if !self.allow_ambient_dbus {
            if self.allow_sway_ipc {
                return Some(query_sway_focused());
            }
            let seat = self.seat().unwrap_or("unknown");
            return Some(Err(anyhow!(
                "get_focused is unavailable on non-seat0 daemon ({seat}): ambient seat0 AT-SPI is disabled (set SWAYSOCK for Sway IPC)"
            )));
        }
        None
    }
}

fn has_env(key: &str) -> bool {
    std::env::var_os(key).is_some_and(|v| !v.is_empty())
}

fn effective_seat(status: &Status) -> Option<&str> {
    if let Some(seat) = status.seat.as_deref().filter(|s| !s.is_empty()) {
        return Some(seat);
    }
    if let Some(seat) = seat_from_device_name(&status.pointer_device) {
        return Some(seat);
    }
    (status.pointer_device == "kmscua absolute pointer").then_some("seat0")
}

fn seat_from_device_name(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("kmscua@")?;
    let (seat, _) = rest.split_once(' ')?;
    (!seat.is_empty()).then_some(seat)
}

fn query_sway_focused() -> Result<String> {
    let output = Command::new("swaymsg")
        .args(["-rt", "get_tree"])
        .output()
        .context("run swaymsg -rt get_tree (SWAYSOCK is set)")?;
    if !output.status.success() {
        bail!(
            "swaymsg -rt get_tree failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    format_sway_tree(&output.stdout)
}

fn format_sway_tree(json: &[u8]) -> Result<String> {
    let tree: Value = serde_json::from_slice(json).context("decode swaymsg get_tree")?;
    let Some(node) = find_focused_node(&tree) else {
        return Ok("No focused window in Sway\n".into());
    };
    let app = node["app_id"]
        .as_str()
        .or_else(|| node["window_properties"]["class"].as_str())
        .or_else(|| node["window_properties"]["instance"].as_str());
    let title = node["name"].as_str();
    let id = node["id"].as_u64();
    let pid = node["pid"].as_u64();
    let mut out = String::new();
    if let Some(app) = app {
        out.push_str(&format!("App: {app}\n"));
    }
    if let Some(title) = title {
        out.push_str(&format!("Window: \"{title}\"\n"));
    }
    let mut meta = Vec::new();
    if let Some(id) = id {
        meta.push(format!("id={id}"));
    }
    if let Some(pid) = pid {
        meta.push(format!("pid={pid}"));
    }
    if !meta.is_empty() {
        out.push_str(&format!("Metadata: {}\n", meta.join(", ")));
    }
    if out.is_empty() {
        Ok("No focused window in Sway\n".into())
    } else {
        Ok(out)
    }
}

fn find_focused_node(node: &Value) -> Option<&Value> {
    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(Value::as_array) {
            for child in children {
                if let Some(found) = find_focused_node(child) {
                    return Some(found);
                }
            }
        }
    }
    (node.get("focused").and_then(Value::as_bool) == Some(true)).then_some(node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kmscua::{Header, Rect, Reply};

    fn status_with(seat: Option<&str>, pointer_device: &str) -> Status {
        Status {
            layout_rev: 1,
            seat: seat.map(str::to_owned),
            version: "0.1.0".into(),
            build_id: "test".into(),
            build: "test".into(),
            uptime_s: 0,
            gpu_driver: Some("vkms".into()),
            displays: vec![],
            desktop: Rect { x: 0, y: 0, width: 1920, height: 1080 },
            layout: None,
            pointer_device: pointer_device.into(),
            keyboard_device: "kmscua keyboard".into(),
            pen_device: String::new(),
            cursor_supported: true,
            requests_served: 0,
        }
    }

    struct StubDaemon(Status);

    impl Backend for StubDaemon {
        fn call(&self, req: &Request) -> Result<Reply> {
            match req {
                Request::Status => Ok(Reply {
                    header: Header { ok: true, error: None, data: serde_json::to_value(&self.0)?, bytes: 0 },
                    payload: vec![],
                }),
                _ => bail!("unexpected"),
            }
        }
    }

    #[test]
    fn seat0_allows_ambient_dbus_and_auto_layout() {
        let s = status_with(Some("seat0"), "kmscua absolute pointer");
        let p = SessionPolicy::from_status_with_sway(Some(&s), false);
        assert_eq!(p.scope, SeatScope::Seat0);
        assert!(p.allow_ambient_dbus);
        assert!(p.can_auto_layout());
        assert!(p.focused_without_atspi(&StubDaemon(s)).is_none());
    }

    #[test]
    fn non_seat0_disables_ambient_dbus_and_atspi_without_swaysock() {
        let s = status_with(Some("seat-kmscua"), "kmscua@seat-kmscua absolute pointer");
        let p = SessionPolicy::from_status_with_sway(Some(&s), false);
        assert_eq!(p.scope, SeatScope::Isolated { seat: "seat-kmscua".into() });
        assert!(!p.allow_ambient_dbus);
        assert!(!p.can_auto_layout());
        let backend = StubDaemon(s);
        let focus = p.focused_without_atspi(&backend).expect("isolated seat must not fall back to AT-SPI");
        let err = focus.unwrap_err().to_string();
        assert!(err.contains("seat-kmscua") && err.contains("SWAYSOCK"), "{err}");
    }

    #[test]
    fn legacy_daemon_without_seat_field_infers_non_seat0_from_pointer_device() {
        let s = status_with(None, "kmscua@seat-kmscua absolute pointer");
        let p = SessionPolicy::from_status_with_sway(Some(&s), false);
        assert_eq!(p.scope, SeatScope::Isolated { seat: "seat-kmscua".into() });
        assert!(!p.allow_ambient_dbus);

        let legacy_seat0 = status_with(None, "kmscua absolute pointer");
        let p0 = SessionPolicy::from_status_with_sway(Some(&legacy_seat0), false);
        assert_eq!(p0.scope, SeatScope::Seat0);
        assert!(p0.allow_ambient_dbus);
    }

    #[test]
    fn non_seat0_with_swaysock_enables_sway_layout() {
        let s = status_with(Some("seat-kmscua"), "kmscua@seat-kmscua absolute pointer");
        let p = SessionPolicy::from_status_with_sway(Some(&s), true);
        assert!(!p.allow_ambient_dbus);
        assert!(p.allow_sway_ipc);
        assert!(p.can_auto_layout());
    }

    #[test]
    fn sway_tree_extracts_focused_leaf() {
        let tree = br#"{
            "id": 1, "focused": false, "nodes": [
                {"id": 2, "focused": false, "nodes": [
                    {"id": 42, "pid": 999, "focused": true, "app_id": "foot", "name": "Shell"}
                ]}
            ]
        }"#;
        let out = format_sway_tree(tree).unwrap();
        assert!(out.contains("App: foot"), "{out}");
        assert!(out.contains("Window: \"Shell\""), "{out}");
        assert!(out.contains("id=42") && out.contains("pid=999"), "{out}");
    }

    #[cfg(feature = "dbus")]
    #[tokio::test]
    async fn non_seat0_handedness_ignores_ambient_gnome_dbus_and_rejects_mutter_layout() {
        let s = status_with(Some("seat-kmscua"), "kmscua@seat-kmscua absolute pointer");
        let backend = StubDaemon(s);
        let p = SessionPolicy::from_status_with_sway(Some(&backend.0), false);
        // Only run the default assertion when KMSCUA_BUTTONS isn't overridden in the test env.
        if std::env::var_os("KMSCUA_BUTTONS").is_none() {
            let h = p.detect_handedness(&backend).await;
            assert!(!h.swapped, "non-seat0 must default to right-handed: {h:?}");
            assert!(h.source.contains("non-seat0 daemon"), "{h:?}");
        }
        let err = p.query_layout().await.unwrap_err().to_string();
        assert!(err.contains("non-seat0 daemon") && err.contains("SWAYSOCK"), "{err}");
    }

    #[test]
    fn unreachable_or_unrecognized_daemon_fails_closed_on_ambient_dbus() {
        let p = SessionPolicy::from_status_with_sway(None, false);
        assert_eq!(p.scope, SeatScope::Unknown);
        assert!(p.is_unknown());
        assert!(!p.allow_ambient_dbus);
        assert!(!p.can_auto_layout());

        let unknown_dev = status_with(None, "custom virtual pointer");
        let p2 = SessionPolicy::from_status_with_sway(Some(&unknown_dev), false);
        assert_eq!(p2.scope, SeatScope::Unknown);
        assert!(!p2.allow_ambient_dbus);
    }
}
