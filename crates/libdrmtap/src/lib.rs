#![allow(dead_code)]
include!(concat!(env!("OUT_DIR"), "/wrapper.rs"));

mod split;
pub use split::{ConvertedFrame, DmaBufDesc, ExportedFrame, RenderContext};

impl Frame {
    pub fn fb_id(&self) -> u32 {
        self.raw.fb_id
    }
}
