use std::time::Duration;

use anyhow::Result;
use kmscua::{Client, ImageFormat, Rect, Reply, Request, Status};

pub(crate) const SAMPLE_SIZE: u32 = 320;

use crate::handedness::Handedness;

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

    fn doctor(&self, buttons: Option<Handedness>) -> String {
        let mut d = crate::doctor(self);
        d.buttons = buttons;
        serde_json::to_string_pretty(&d).unwrap_or_default()
    }
}
