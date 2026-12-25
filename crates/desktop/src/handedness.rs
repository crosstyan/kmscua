use std::collections::HashMap;
use std::process::Command;

use kmscua::Button;
use serde::Serialize;
#[cfg(feature = "dbus")]
use zbus::zvariant::OwnedValue;

const POINTER_SUFFIX: &str = "absolute pointer";

#[derive(Debug, Clone, Serialize)]
pub struct Handedness {
    pub swapped: bool,
    pub source: String,
}

impl Handedness {
    pub fn normal(source: impl Into<String>) -> Self {
        Self { swapped: false, source: source.into() }
    }

    pub fn physical(&self, logical: Button) -> Button {
        match (self.swapped, logical) {
            (true, Button::Left) => Button::Right,
            (true, Button::Right) => Button::Left,
            (_, b) => b,
        }
    }
}

pub fn from_env() -> Option<Handedness> {
    let v = std::env::var("KMSCUA_BUTTONS").ok()?;
    match v.to_ascii_lowercase().as_str() {
        "swapped" | "left-handed" => Some(Handedness { swapped: true, source: "KMSCUA_BUTTONS".into() }),
        "normal" | "right-handed" => Some(Handedness::normal("KMSCUA_BUTTONS")),
        _ => {
            log::warn!("KMSCUA_BUTTONS={v} ignored: want swapped or normal");
            None
        }
    }
}

pub async fn detect() -> Handedness {
    if let Some(h) = from_env() {
        return h;
    }
    #[cfg(feature = "dbus")]
    if let Ok(conn) = zbus::Connection::session().await {
        if let Some(h) = kwin(&conn).await {
            return h;
        }
        if has_owner(&conn, "org.gnome.Mutter.DisplayConfig").await {
            return gnome()
                .unwrap_or_else(|| Handedness::normal("GNOME, gsettings unreadable; assuming right-handed"));
        }
    }
    if std::env::var_os("SWAYSOCK").is_some() {
        if let Some(h) = sway() {
            return h;
        }
    }
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        if let Some(h) = hyprland() {
            return h;
        }
    }
    Handedness::normal(
        "no compositor setting found; assuming right-handed (set KMSCUA_BUTTONS=swapped to override)",
    )
}

#[cfg(feature = "dbus")]
async fn has_owner(conn: &zbus::Connection, name: &str) -> bool {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(conn).await else {
        return false;
    };
    let Ok(name) = zbus::names::BusName::try_from(name) else {
        return false;
    };
    dbus.name_has_owner(name).await.unwrap_or(false)
}

#[cfg(feature = "dbus")]
async fn get_prop(conn: &zbus::Connection, path: &str, iface: &str, prop: &str) -> Option<OwnedValue> {
    let reply = conn
        .call_method(
            Some("org.kde.KWin"),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(iface, prop),
        )
        .await
        .ok()?;
    reply.body().deserialize::<OwnedValue>().ok()
}

#[cfg(feature = "dbus")]
async fn kwin(conn: &zbus::Connection) -> Option<Handedness> {
    let names: Vec<String> =
        get_prop(conn, "/org/kde/KWin/InputDevice", "org.kde.KWin.InputDeviceManager", "devicesSysNames")
            .await?
            .try_into()
            .ok()?;
    for sys in names {
        let path = format!("/org/kde/KWin/InputDevice/{sys}");
        let iface = "org.kde.KWin.InputDevice";
        let Some(name) = get_prop(conn, &path, iface, "name").await.and_then(|v| String::try_from(v).ok())
        else {
            continue;
        };
        if !(name.starts_with("kmscua") && name.ends_with(POINTER_SUFFIX)) {
            continue;
        }
        let left = get_prop(conn, &path, iface, "leftHanded").await.and_then(|v| bool::try_from(v).ok())?;
        return Some(Handedness {
            swapped: left,
            source: format!("KWin device {sys} ({name}) leftHanded={left}"),
        });
    }
    Some(Handedness::normal("KWin lists no kmscua pointer; assuming right-handed"))
}

#[cfg(feature = "dbus")]
fn gnome() -> Option<Handedness> {
    let out = Command::new("gsettings")
        .args(["get", "org.gnome.desktop.peripherals.mouse", "left-handed"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Some(Handedness {
        swapped: v == "true",
        source: format!("GNOME org.gnome.desktop.peripherals.mouse left-handed={v}"),
    })
}

pub(crate) fn sway() -> Option<Handedness> {
    let out = Command::new("swaymsg").args(["-t", "get_inputs", "-r"]).output().ok()?;
    let inputs: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).ok()?;
    let dev = inputs.iter().find(|i| {
        i["name"].as_str().is_some_and(|n| n.starts_with("kmscua") && n.ends_with(POINTER_SUFFIX))
    })?;
    let v = dev["libinput"]["left_handed"].as_str()?;
    Some(Handedness {
        swapped: v == "enabled",
        source: format!("sway input {} left_handed={v}", dev["identifier"]),
    })
}

fn hyprland() -> Option<Handedness> {
    let out = Command::new("hyprctl").args(["getoption", "input:left_handed", "-j"]).output().ok()?;
    let v: HashMap<String, serde_json::Value> = serde_json::from_slice(&out.stdout).ok()?;
    let on = v.get("int")?.as_i64()? != 0;
    Some(Handedness { swapped: on, source: format!("Hyprland input:left_handed={}", on as u8) })
}
