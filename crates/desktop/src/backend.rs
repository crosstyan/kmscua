use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use kmscua::{Client, ImageFormat, Rect, Reply, Request, Status};
use rustix::fs::{open, statat, AtFlags, FileType, Mode, OFlags};

pub(crate) const SAMPLE_SIZE: u32 = 320;

use crate::handedness::Handedness;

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

pub fn check_private_socket_pin(dir: &Path, dir_pin: &File) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let dir_meta = dir.symlink_metadata().context("private session directory missing")?;
    let pinned_dir = dir_pin.metadata()?;
    ensure!(
        dir_meta.is_dir() && (dir_meta.dev(), dir_meta.ino()) == (pinned_dir.dev(), pinned_dir.ino()),
        "private session directory replaced"
    );
    let st = statat(dir_pin, "control.sock", AtFlags::SYMLINK_NOFOLLOW)
        .context("private control socket missing")?;
    ensure!(
        FileType::from_raw_mode(st.st_mode) == FileType::Socket,
        "private control.sock is not a Unix socket"
    );
    Ok((st.st_dev as u64, st.st_ino as u64))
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

    fn doctor(&self, buttons: Option<Handedness>) -> String {
        let v = match self.call(&Request::Status).and_then(|r| r.data::<Status>()) {
            Ok(s) => serde_json::json!({ "daemon": s, "buttons": buttons }),
            Err(e) => {
                serde_json::json!({ "daemon": null, "daemon_error": format!("{e:#}"), "buttons": buttons })
            }
        };
        serde_json::to_string_pretty(&v).unwrap_or_default()
    }
}

impl Backend for Client {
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
