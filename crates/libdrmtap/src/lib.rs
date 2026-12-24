#![allow(dead_code)]
include!(concat!(env!("OUT_DIR"), "/wrapper.rs"));

mod split;
pub use split::{ExportedFrame, RenderContext};
