//! Pass a scanout between processes without mapping its pixels in the exporter.

use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::ptr;

use serde::{Deserialize, Serialize};

use super::{check, ffi, DrmTap, Error, Frame, Result};

/// Serializable metadata for one scanout. All its planes share the same DMA-BUF.
/// The file descriptor itself travels separately via SCM_RIGHTS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DmaBufDesc {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub modifier: u64,
    pub fb_id: u32,
    pub num_planes: u32,
    pub offsets: [u32; 4],
    pub pitches: [u32; 4],
    pub hdr_eotf: u32,
    pub hdr_max_nits: u32,
}

#[derive(Debug)]
pub struct ExportedFrame {
    pub desc: DmaBufDesc,
    pub fd: OwnedFd,
}

fn invalid(message: &str) -> Error {
    Error {
        code: -libc::EINVAL,
        message: message.into(),
    }
}

impl DmaBufDesc {
    /// Bound the staging allocation before conversion. libdrmtap additionally
    /// verifies the FD type, backing size and plane extents before importing.
    fn buffer_size(&self) -> Result<usize> {
        // Same limits as drmtap_validate_fb_dims and validate_fb_size.
        const MAX_DIM: u32 = 32768;
        const MAX_BYTES: u64 = 7680 * 4320 * 4;
        let bpp = match &self.format.to_le_bytes() {
            b"XR24" | b"AR24" | b"XB24" | b"AB24" | b"XR30" | b"AR30" | b"XB30" | b"AB30" => 4,
            b"XR48" | b"AR48" | b"XB48" | b"AB48" | b"XR4H" | b"AR4H" | b"XB4H" | b"AB4H" => 8,
            _ => return Err(invalid("unsupported DMA-BUF fourcc")),
        };
        let bytes = u64::from(self.pitches[0]) * u64::from(self.height);
        if !(1..=MAX_DIM).contains(&self.width)
            || !(1..=MAX_DIM).contains(&self.height)
            || self.pitches[0] < self.width * bpp
            || self.pitches[0] & 3 != 0
            || bytes > MAX_BYTES
            || self.num_planes > 4
        {
            return Err(invalid("invalid DMA-BUF geometry"));
        }
        Ok(bytes as usize)
    }

    fn with_fd(self, fd: &OwnedFd) -> ffi::drmtap_dmabuf_desc {
        ffi::drmtap_dmabuf_desc {
            dma_buf_fd: fd.as_raw_fd(),
            width: self.width,
            height: self.height,
            format: self.format,
            modifier: self.modifier,
            fb_id: self.fb_id,
            num_planes: self.num_planes,
            offsets: self.offsets,
            pitches: self.pitches,
            hdr_eotf: self.hdr_eotf,
            hdr_max_nits: self.hdr_max_nits,
        }
    }
}

impl DrmTap {
    /// The GPU that owns this scanout, if it has a render node.
    pub fn render_node(&self) -> Option<String> {
        let node = unsafe { ffi::drmtap_render_node(self.ctx) };
        // The string belongs to the context. Copy it before the next call.
        (!node.is_null()).then(|| {
            unsafe { CStr::from_ptr(node) }
                .to_string_lossy()
                .into_owned()
        })
    }

    /// Export a fresh FD on every grab, even if the framebuffer ID was reused.
    /// The compositor can repaint this buffer. Convert it promptly.
    pub fn export(&mut self) -> Result<ExportedFrame> {
        let mut desc = unsafe { std::mem::zeroed::<ffi::drmtap_dmabuf_desc>() };
        let mut raw = unsafe { std::mem::zeroed::<ffi::drmtap_frame_info>() };
        check(self.ctx, unsafe {
            ffi::drmtap_grab_desc(self.ctx, &mut desc, &mut raw)
        })?;
        // Frame::drop releases the original FD, mapping and GEM handle, even
        // if duplicating the FD fails. Never take ownership of the alias in desc.
        let frame = Frame { ctx: self.ctx, raw };
        if desc.dma_buf_fd < 0 || desc.dma_buf_fd != frame.dma_buf_fd() {
            return Err(invalid("no transferable DMA-BUF"));
        }
        let desc = DmaBufDesc {
            width: desc.width,
            height: desc.height,
            format: desc.format,
            modifier: desc.modifier,
            fb_id: desc.fb_id,
            num_planes: desc.num_planes,
            offsets: desc.offsets,
            pitches: desc.pitches,
            hdr_eotf: desc.hdr_eotf,
            hdr_max_nits: desc.hdr_max_nits,
        };
        desc.buffer_size()?;
        // SAFETY: the captured frame owns the FD until the end of this call.
        let fd = unsafe { BorrowedFd::borrow_raw(frame.dma_buf_fd()) }
            .try_clone_to_owned()
            .map_err(|e| Error {
                code: -e.raw_os_error().unwrap_or(libc::EIO),
                message: format!("duplicate DMA-BUF: {e}"),
            })?;
        Ok(ExportedFrame { desc, fd })
    }
}

/// Conversion and cleanup use thread-local EGL state. The raw pointer keeps
/// this context !Send and !Sync.
pub struct RenderContext {
    ctx: *mut ffi::drmtap_ctx,
    pixels: Vec<u8>,
}

/// Linear 8-bit scanout pixels, valid until the next conversion. Observe the
/// returned fourcc and row stride, which may differ from the input.
#[derive(Debug)]
pub struct ConvertedFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32,
    pub data: &'a [u8],
}

impl RenderContext {
    /// Open the exporter's render node, or let libdrmtap select one.
    pub fn open(node: Option<&str>) -> Result<Self> {
        // A node name can come from IPC. Restrict what the library opens R/W.
        let node = node
            .map(|path| {
                let suffix = path.strip_prefix("/dev/dri/renderD").unwrap_or("");
                if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(invalid("expected /dev/dri/renderD<number>"));
                }
                CString::new(path).map_err(|_| invalid("invalid render node"))
            })
            .transpose()?;
        let ctx =
            unsafe { ffi::drmtap_open_render(node.as_ref().map_or(ptr::null(), |s| s.as_ptr())) };
        if ctx.is_null() {
            check(ctx, -1)?;
        }
        Ok(Self {
            ctx,
            pixels: Vec::new(),
        })
    }

    pub fn convert(&mut self, desc: &DmaBufDesc, fd: &OwnedFd) -> Result<ConvertedFrame<'_>> {
        // The CPU detiler can retain the source pitch. Use initialized storage
        // so even untouched row padding is safe to expose as a byte slice.
        let size = desc.buffer_size()?;
        if self.pixels.len() < size {
            self.pixels.resize(size, 0);
        }
        // The CPU reducers access rows as uint32_t words. Check the base as
        // well as the pitch because a custom allocator may byte-align a Vec<u8>.
        if !self.pixels.as_ptr().cast::<u32>().is_aligned() {
            return Err(invalid("unaligned conversion buffer"));
        }
        let dst = self.pixels.as_mut_ptr().cast();
        let input = desc.with_fd(fd);
        let mut out = unsafe { std::mem::zeroed::<ffi::drmtap_frame_info>() };
        // SAFETY: pixels and fd remain live across the synchronous call. Clear
        // the output pointer on either result before the Vec can move or grow.
        // A converted output never owns the FD and must not go through Frame::drop.
        unsafe {
            check(self.ctx, ffi::drmtap_set_output_buffer(self.ctx, dst, size))?;
            let ret = ffi::drmtap_convert_dmabuf(self.ctx, &input, &mut out);
            ffi::drmtap_set_output_buffer(self.ctx, ptr::null_mut(), 0);
            check(self.ctx, ret)?;
        }
        if out.data != dst
            || out.width != desc.width
            || out.height != desc.height
            || out.stride < desc.width * 4
            || out.stride > desc.pitches[0]
            || !matches!(
                &out.format.to_le_bytes(),
                b"XR24" | b"AR24" | b"XB24" | b"AB24"
            )
        {
            return Err(invalid("invalid converted frame"));
        }
        Ok(ConvertedFrame {
            width: out.width,
            height: out.height,
            stride: out.stride,
            format: out.format,
            data: &self.pixels[..out.stride as usize * out.height as usize],
        })
    }
}

impl Drop for RenderContext {
    fn drop(&mut self) {
        unsafe { ffi::drmtap_close(self.ctx) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    fn example() -> DmaBufDesc {
        DmaBufDesc {
            width: 1920,
            height: 1080,
            format: u32::from_le_bytes(*b"XR30"),
            modifier: 0x0100_0000_0000_0004,
            fb_id: 51,
            num_planes: 2,
            offsets: [0, 8847360, 0, 0],
            pitches: [8192, 128, 0, 0],
            hdr_eotf: ffi::DRMTAP_EOTF_PQ,
            hdr_max_nits: 800,
        }
    }

    #[test]
    fn metadata_uses_only_the_receivers_fd() {
        let desc = example();
        assert_eq!(desc.buffer_size().unwrap(), 8192 * 1080);
        let mut json = serde_json::to_value(desc).unwrap();
        assert!(json.get("dma_buf_fd").is_none());
        let received: DmaBufDesc = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(received, desc);
        let fd: OwnedFd = File::open("/dev/null").unwrap().into();
        let raw = received.with_fd(&fd);
        assert_eq!(raw.dma_buf_fd, fd.as_raw_fd());
        assert_eq!(raw.modifier, desc.modifier);
        assert_eq!(raw.offsets, desc.offsets);
        assert_eq!(raw.pitches, desc.pitches);
        assert_eq!(raw.hdr_eotf, desc.hdr_eotf);
        assert_eq!(raw.hdr_max_nits, desc.hdr_max_nits);
        json["dma_buf_fd"] = 1.into();
        assert!(serde_json::from_value::<DmaBufDesc>(json).is_err());
    }

    #[test]
    fn rejects_invalid_geometry_before_allocating() {
        for desc in [
            DmaBufDesc {
                num_planes: 5,
                ..example()
            },
            DmaBufDesc {
                width: u32::MAX,
                ..example()
            },
            DmaBufDesc {
                height: 0,
                ..example()
            },
            DmaBufDesc {
                pitches: [u32::MAX; 4],
                ..example()
            },
            DmaBufDesc {
                pitches: [100; 4],
                ..example()
            },
            DmaBufDesc {
                pitches: [8193; 4],
                ..example()
            },
            DmaBufDesc {
                format: u32::from_le_bytes(*b"XR4H"),
                ..example()
            },
            DmaBufDesc {
                format: 0,
                ..example()
            },
        ] {
            assert!(desc.buffer_size().is_err());
        }
    }

    #[test]
    fn disallows_arbitrary_paths() {
        for node in [
            "/dev/null",
            "/dev/dri/renderD",
            "/dev/dri/renderD123/../card0",
            "/dev/dri/renderD0\0",
        ] {
            assert!(RenderContext::open(Some(node)).is_err());
        }
    }

    #[test]
    fn conversion_rejects_non_dmabuf_and_keeps_fd_owned_by_caller() {
        // Use a harmless stand-in for the render node. The converter must
        // reject the non-DMA-BUF before trying to initialize EGL.
        let ctx = unsafe { ffi::drmtap_open_render(c"/dev/null".as_ptr()) };
        assert!(!ctx.is_null());
        let mut renderer = RenderContext {
            ctx,
            pixels: Vec::new(),
        };
        let fd: OwnedFd = File::open("/dev/null").unwrap().into();
        let err = renderer.convert(&example(), &fd).unwrap_err();
        assert_eq!(err.code, -libc::EINVAL);
        drop(renderer);
        assert!(fd.try_clone().is_ok());
    }
}
