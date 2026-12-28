use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use kmscua::{Client, ImageFormat, Rect, Reply, Request, Status};
use rustix::fs::{open, statat, AtFlags, FileType, Mode, OFlags};

pub(crate) const SAMPLE_SIZE: u32 = 320;
pub const VIRTUAL_SOCKET: &str = "/run/kmscua-virtual/cuad/cuad.sock";

use crate::handedness::Handedness;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendTier {
    Tier1,
    Tier2,
}

impl BackendTier {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Tier1 => 1,
            Self::Tier2 => 2,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tier1 => "tier1",
            Self::Tier2 => "tier2",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendInfo {
    pub id: &'static str,
    pub tier: BackendTier,
    pub offscreen: bool,
    pub lazy: bool,
}

impl BackendInfo {
    pub const KMS: Self = Self { id: "kms", tier: BackendTier::Tier1, offscreen: false, lazy: false };
    pub const VIRTUAL: Self = Self { id: "virtual", tier: BackendTier::Tier2, offscreen: true, lazy: false };
    pub const SWAY: Self = Self { id: "sway", tier: BackendTier::Tier1, offscreen: true, lazy: false };
    pub const SWAY_LAZY: Self =
        Self { id: "sway:lazy", tier: BackendTier::Tier1, offscreen: true, lazy: true };
    pub const X11: Self = Self { id: "x11", tier: BackendTier::Tier2, offscreen: true, lazy: false };
}

pub fn is_virtual_socket_path(path: &Path) -> bool {
    path.starts_with("/run/kmscua-virtual")
}

#[derive(Clone)]
pub enum Endpoint {
    Untracked,
    Private { dir: PathBuf, dir_pin: Arc<File>, original_pin: Arc<File> },
    Cuad { path: PathBuf },
}

pub fn open_cuad_socket_pin(path: &Path) -> Result<(Arc<File>, (u64, u64))> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let fd = open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty())
        .with_context(|| format!("connect to cuad at {}", path.display()))?;
    let file = File::from(fd);
    let meta = file.metadata().with_context(|| format!("inspect cuad socket {}", path.display()))?;
    ensure!(meta.file_type().is_socket(), "{} is not a Unix socket", path.display());
    let id = (meta.dev(), meta.ino());
    Ok((Arc::new(file), id))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivatePinStatus {
    Matching((u64, u64)),
    Replaced,
    Missing,
    Indeterminate(String),
}

fn classify_pin_io_error(err: &std::io::Error) -> PrivatePinStatus {
    match err.raw_os_error() {
        Some(code) if code == rustix::io::Errno::NOENT.raw_os_error() => PrivatePinStatus::Missing,
        Some(code) if code == rustix::io::Errno::NOTDIR.raw_os_error() => PrivatePinStatus::Missing,
        Some(code) if code == rustix::io::Errno::LOOP.raw_os_error() => PrivatePinStatus::Replaced,
        _ => match err.kind() {
            std::io::ErrorKind::NotFound => PrivatePinStatus::Missing,
            _ => PrivatePinStatus::Indeterminate(err.to_string()),
        },
    }
}

pub fn inspect_private_socket_pin(
    dir: &Path,
    dir_pin: &File,
    orig_sock_id: Option<(u64, u64)>,
) -> PrivatePinStatus {
    inspect_private_socket_pin_with_uid(dir, dir_pin, orig_sock_id, None)
}

pub fn inspect_private_socket_pin_with_uid(
    dir: &Path,
    dir_pin: &File,
    orig_sock_id: Option<(u64, u64)>,
    expected_uid: Option<u32>,
) -> PrivatePinStatus {
    use std::os::unix::fs::MetadataExt;

    let pinned_dir = match dir_pin.metadata() {
        Ok(m) => m,
        Err(e) => return classify_pin_io_error(&e),
    };
    let dir_meta = match dir.symlink_metadata() {
        Ok(m) => m,
        Err(e) => return classify_pin_io_error(&e),
    };
    if !dir_meta.is_dir() || (dir_meta.dev(), dir_meta.ino()) != (pinned_dir.dev(), pinned_dir.ino()) {
        return PrivatePinStatus::Replaced;
    }
    let st = match statat(dir_pin, "control.sock", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(s) => s,
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => {
            return PrivatePinStatus::Missing;
        }
        Err(rustix::io::Errno::LOOP) => return PrivatePinStatus::Replaced,
        Err(errno) => return PrivatePinStatus::Indeterminate(std::io::Error::from(errno).to_string()),
    };
    if FileType::from_raw_mode(st.st_mode) != FileType::Socket {
        return PrivatePinStatus::Replaced;
    }
    if let Some(uid) = expected_uid {
        if st.st_uid != uid {
            return PrivatePinStatus::Replaced;
        }
    }
    let cur_id = (st.st_dev as u64, st.st_ino as u64);
    if orig_sock_id == Some(cur_id) {
        PrivatePinStatus::Matching(cur_id)
    } else {
        PrivatePinStatus::Replaced
    }
}

pub trait Backend: Send + Sync {
    fn call(&self, req: &Request) -> Result<Reply>;

    fn sample(&self, region: Option<Rect>) -> Result<image::RgbaImage> {
        let reply = self.call(&Request::Screenshot {
            max_side: Some(SAMPLE_SIZE),
            format: ImageFormat::Png,
            quality: None,
            cursor: Some(false),
            region,
        })?;
        Ok(image::load_from_memory(&reply.payload)?.into_rgba8())
    }

    fn call_timeout(&self, req: &Request, timeout: Duration) -> Result<Reply> {
        let _ = timeout;
        self.call(req)
    }

    /// Interrupt active in-flight holds/sleeps before final shutdown cleanup without
    /// rejecting the follow-up release call itself.
    fn interrupt_active(&self) {}

    fn shutdown(&self) {}

    /// Whether input gestures must be guarded by a verified nonzero `layout_rev`.
    fn requires_layout_guard(&self) -> bool {
        false
    }

    fn supports_holds(&self) -> bool {
        true
    }

    fn supports_pen(&self) -> bool {
        false
    }

    fn types_unicode(&self) -> bool {
        false
    }

    fn focused(&self) -> Option<Result<String>> {
        None
    }

    fn handedness(&self) -> Option<Handedness> {
        None
    }

    fn endpoint(&self) -> Endpoint {
        Endpoint::Untracked
    }

    fn pinned_for_tool(&self, _pin: &Arc<File>) -> Option<Arc<dyn Backend>> {
        None
    }

    fn window_count(&self) -> Option<u32> {
        None
    }

    fn backend_info(&self) -> BackendInfo {
        BackendInfo { id: "custom", tier: BackendTier::Tier2, offscreen: false, lazy: false }
    }

    fn doctor(&self, buttons: Option<Handedness>) -> String {
        let info = self.backend_info();
        let v = match self.call(&Request::Status).and_then(|r| r.data::<Status>()) {
            Ok(s) => serde_json::json!({
                "backend": info.id,
                "tier": info.tier.as_u8(),
                "daemon": s,
                "buttons": buttons
            }),
            Err(e) => {
                serde_json::json!({
                    "backend": info.id,
                    "tier": info.tier.as_u8(),
                    "daemon": null,
                    "daemon_error": format!("{e:#}"),
                    "buttons": buttons
                })
            }
        };
        serde_json::to_string_pretty(&v).unwrap_or_default()
    }
}

impl Backend for Client {
    fn backend_info(&self) -> BackendInfo {
        if is_virtual_socket_path(self.socket_path()) {
            BackendInfo::VIRTUAL
        } else {
            BackendInfo::KMS
        }
    }

    fn supports_pen(&self) -> bool {
        true
    }

    fn requires_layout_guard(&self) -> bool {
        true
    }

    fn shutdown(&self) {
        Client::shutdown(self);
    }

    fn call(&self, req: &Request) -> Result<Reply> {
        Client::call(self, req)
    }

    fn call_timeout(&self, req: &Request, timeout: Duration) -> Result<Reply> {
        self.with_timeout(timeout).call(req)
    }

    fn endpoint(&self) -> Endpoint {
        Endpoint::Cuad { path: self.socket_path().to_path_buf() }
    }

    fn pinned_for_tool(&self, pin: &Arc<File>) -> Option<Arc<dyn Backend>> {
        Some(Arc::new(self.with_expected_socket(pin.clone())))
    }

    fn doctor(&self, buttons: Option<Handedness>) -> String {
        let mut d = crate::doctor(self);
        d.buttons = buttons;
        serde_json::to_string_pretty(&d).unwrap_or_default()
    }
}

/// A `cuad` client with an explicit `BackendInfo` tag (for `--backend kms:<socket>` and
/// `--backend virtual:<socket>` so explicit selection always reports its declared backend/tier).
pub struct TaggedClient {
    client: Client,
    info: BackendInfo,
}

impl TaggedClient {
    pub fn kms(client: Client) -> Self {
        Self { client, info: BackendInfo::KMS }
    }

    pub fn virtual_kms(client: Client) -> Self {
        Self { client, info: BackendInfo::VIRTUAL }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }
}

impl Backend for TaggedClient {
    fn backend_info(&self) -> BackendInfo {
        self.info
    }

    fn supports_pen(&self) -> bool {
        self.client.supports_pen()
    }

    fn requires_layout_guard(&self) -> bool {
        self.client.requires_layout_guard()
    }

    fn shutdown(&self) {
        self.client.shutdown();
    }

    fn call(&self, req: &Request) -> Result<Reply> {
        self.client.call(req)
    }

    fn call_timeout(&self, req: &Request, timeout: Duration) -> Result<Reply> {
        self.client.call_timeout(req, timeout)
    }

    fn endpoint(&self) -> Endpoint {
        self.client.endpoint()
    }

    fn pinned_for_tool(&self, pin: &Arc<File>) -> Option<Arc<dyn Backend>> {
        Some(Arc::new(Self { client: self.client.with_expected_socket(pin.clone()), info: self.info }))
    }

    fn doctor(&self, buttons: Option<Handedness>) -> String {
        let mut d = crate::doctor(&self.client);
        d.backend = self.info.id;
        d.tier = self.info.tier.as_u8();
        d.buttons = buttons;
        serde_json::to_string_pretty(&d).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_info_and_tier_classify_kms_and_virtual_sockets() {
        assert_eq!((BackendTier::Tier1.as_u8(), BackendTier::Tier1.as_str()), (1, "tier1"));
        assert_eq!((BackendTier::Tier2.as_u8(), BackendTier::Tier2.as_str()), (2, "tier2"));

        let phys = Client::new(kmscua::DEFAULT_SOCKET);
        assert_eq!(phys.backend_info(), BackendInfo::KMS);

        let virt = Client::new(VIRTUAL_SOCKET);
        assert_eq!(virt.backend_info(), BackendInfo::VIRTUAL);
        assert!(!is_virtual_socket_path(Path::new("/run/kmscua-virtual2/cuad.sock")));

        let tagged_virt = TaggedClient::virtual_kms(Client::new("/tmp/custom-virt.sock"));
        assert_eq!(tagged_virt.backend_info(), BackendInfo::VIRTUAL);
        let v_doc: serde_json::Value = serde_json::from_str(&tagged_virt.doctor(None)).unwrap();
        assert_eq!(v_doc["backend"], "virtual");
        assert_eq!(v_doc["tier"], 2);

        let tagged_kms = TaggedClient::kms(Client::new("/run/kmscua-virtual/cuad/cuad.sock"));
        assert_eq!(tagged_kms.backend_info(), BackendInfo::KMS);
        let k_doc: serde_json::Value = serde_json::from_str(&tagged_kms.doctor(None)).unwrap();
        assert_eq!(k_doc["backend"], "kms");
        assert_eq!(k_doc["tier"], 1);
    }
}
