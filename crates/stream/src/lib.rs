//! Local scanout streaming between cuad and a trusted user-session renderer.
//!
//! The initial request/reply uses the standard cuad framing. Each subsequent
//! message is a little-endian u32 length and a JSON FrameHeader. SCM_RIGHTS
//! on the first byte carries one fresh DMA-BUF fd, even when fb_id repeats.
//! The consumer returns a one-byte requested frame rate per converted frame.
//! A framing or conversion error ends the stream.

use std::io::{IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use image::RgbaImage;
use kmscua_proto::{Header, Rect, Request};
use libdrmtap::{DmaBufDesc, RenderContext};
use rustix::io::retry_on_intr;
use rustix::net::{
    recvmsg, sendmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
};
use serde::{Deserialize, Serialize};

const MAX_HEADER: usize = 4096;
pub const MAX_FPS: u8 = 60;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FrameHeader {
    pub seq: u64,
    pub layout_rev: u64,
    pub captured_us: u64,
    pub render_node: Option<String>,
    pub desc: DmaBufDesc,
    /// Desktop rectangle covered by this scanout.
    pub region: Rect,
}

pub fn send_frame(mut socket: &UnixStream, header: &FrameHeader, fd: &OwnedFd) -> Result<()> {
    let mut bytes = vec![0; 4];
    serde_json::to_writer(&mut bytes, header)?;
    let len = bytes.len() - 4;
    ensure!(len <= MAX_HEADER, "stream frame header too long");
    bytes[..4].copy_from_slice(&(len as u32).to_le_bytes());

    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let rights = [fd.as_fd()];
    ensure!(
        control.push(SendAncillaryMessage::ScmRights(&rights)),
        "cannot attach scanout fd"
    );
    let sent = retry_on_intr(|| {
        sendmsg(
            socket,
            &[IoSlice::new(&bytes)],
            &mut control,
            SendFlags::NOSIGNAL,
        )
    })
    .context("send stream frame")?;
    ensure!(sent > 0, "stream socket closed while sending");
    // A short send already transferred the fd. Never transmit it twice.
    socket
        .write_all(&bytes[sent..])
        .context("finish stream frame")
}

/// Receive the fd with exactly one byte so we never consume another
/// frame's ancillary data. rustix closes unconsumed fds even on errors.
fn recv_first_byte(socket: &UnixStream, first: &mut u8) -> Result<OwnedFd> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut data = [IoSliceMut::new(std::slice::from_mut(first))];
    let msg = retry_on_intr(|| recvmsg(socket, &mut data, &mut control, RecvFlags::CMSG_CLOEXEC))
        .context("receive stream frame")?;
    ensure!(msg.bytes == 1, "stream ended");
    ensure!(
        !msg.flags.contains(ReturnFlags::CTRUNC),
        "truncated stream control data"
    );
    let mut fd = None;
    for item in control.drain() {
        let RecvAncillaryMessage::ScmRights(rights) = item else {
            bail!("unexpected stream control message");
        };
        for received in rights {
            ensure!(fd.is_none(), "extra scanout fd");
            fd = Some(received);
        }
    }
    fd.context("missing scanout fd")
}

pub fn recv_frame(mut socket: &UnixStream) -> Result<(FrameHeader, OwnedFd)> {
    let mut len = [0; 4];
    let fd = recv_first_byte(socket, &mut len[0])?;
    socket
        .read_exact(&mut len[1..])
        .context("read stream frame length")?;
    let size = u32::from_le_bytes(len) as usize;
    ensure!(
        (1..=MAX_HEADER).contains(&size),
        "invalid stream header size {size}"
    );
    let mut body = [0; MAX_HEADER];
    socket
        .read_exact(&mut body[..size])
        .context("read stream frame header")?;
    let header = serde_json::from_slice(&body[..size]).context("decode stream frame header")?;
    Ok((header, fd))
}

pub fn send_ack(mut socket: &UnixStream, fps: u8) -> Result<()> {
    ensure!(
        (1..=MAX_FPS).contains(&fps),
        "invalid requested frame rate {fps}"
    );
    socket
        .write_all(&[fps])
        .context("send stream acknowledgement")
}

pub fn recv_ack(mut socket: &UnixStream) -> Result<u8> {
    let mut rate = [0];
    socket
        .read_exact(&mut rate)
        .context("read stream acknowledgement")?;
    ensure!(
        (1..=MAX_FPS).contains(&rate[0]),
        "invalid requested frame rate {}",
        rate[0]
    );
    Ok(rate[0])
}

/// Blocking client. The render context and its cached EGL imports stay
/// on the thread that opened this stream.
pub struct Stream {
    socket: UnixStream,
    fps: u8,
    renderer: Option<(u64, Option<String>, RenderContext)>,
}

impl Stream {
    pub fn open(path: &Path, fps: u8) -> Result<Self> {
        let socket = UnixStream::connect(path)
            .with_context(|| format!("connect to cuad at {}", path.display()))?;
        Self::start(socket, fps)
    }

    fn start(mut socket: UnixStream, fps: u8) -> Result<Self> {
        ensure!(
            (1..=MAX_FPS).contains(&fps),
            "invalid requested frame rate {fps}"
        );
        let timeout = Some(Duration::from_secs(20));
        socket.set_read_timeout(timeout)?;
        socket.set_write_timeout(timeout)?;
        let json = serde_json::to_vec(&Request::Stream { fps })?;
        kmscua_proto::write_frame(&mut socket, &json, &[])?;
        let reply: Header = serde_json::from_slice(&kmscua_proto::read_json_frame(&mut socket)?)?;
        if !reply.ok {
            bail!(
                "cuad stream: {}",
                reply.error.as_deref().unwrap_or("request rejected")
            );
        }
        ensure!(reply.bytes == 0, "unexpected payload in stream handshake");
        Ok(Self {
            socket,
            fps,
            renderer: None,
        })
    }

    /// Change the requested rate on the next acknowledgement.
    pub fn set_fps(&mut self, fps: u8) {
        self.fps = fps.clamp(1, MAX_FPS);
    }

    /// Duplicate the socket so the owner can call `shutdown(Shutdown::Both)`
    /// while a render thread blocks on the next frame. Do not read or write
    /// through this handle, as doing so would corrupt the stream framing.
    pub fn interrupter(&self) -> std::io::Result<UnixStream> {
        self.socket.try_clone()
    }

    /// Materialize an owned, opaque RGBA image before returning credit.
    pub fn next_frame(&mut self) -> Result<(FrameHeader, RgbaImage)> {
        let result = self.read_and_render();
        if result.is_err() {
            // A failed conversion cannot return credit. Wake the producer
            // instead of making it wait for a timeout or for Stream::drop.
            let _ = self.socket.shutdown(std::net::Shutdown::Both);
        }
        result
    }

    fn read_and_render(&mut self) -> Result<(FrameHeader, RgbaImage)> {
        let (header, fd) = recv_frame(&self.socket)?;
        let reuse = self
            .renderer
            .as_ref()
            .is_some_and(|(rev, node, _)| *rev == header.layout_rev && *node == header.render_node);
        if !reuse {
            // Drop the old context before binding the new one on this thread.
            self.renderer = None;
            let ctx = RenderContext::open(header.render_node.as_deref())?;
            self.renderer = Some((header.layout_rev, header.render_node.clone(), ctx));
        }
        let (_, _, ctx) = self.renderer.as_mut().expect("initialized above");
        let frame = ctx.convert(&header.desc, &fd)?;
        let image = to_rgba(
            frame.width,
            frame.height,
            frame.stride,
            frame.format,
            frame.data,
        )?;
        send_ack(&self.socket, self.fps)?;
        Ok((header, image))
    }
}

fn to_rgba(width: u32, height: u32, stride: u32, format: u32, pixels: &[u8]) -> Result<RgbaImage> {
    let swap = match &format.to_le_bytes() {
        b"XR24" | b"AR24" => true,
        b"XB24" | b"AB24" => false,
        _ => bail!("unsupported converted scanout format {format:#x}"),
    };
    ensure!(
        width > 0 && height > 0 && width <= stride / 4,
        "invalid scanout dimensions"
    );
    let stride = stride as usize;
    ensure!(
        height as usize <= pixels.len() / stride,
        "truncated scanout pixels"
    );
    let row = width as usize * 4;
    let mut image = RgbaImage::new(width, height);
    for (dst, src) in image
        .as_mut()
        .chunks_exact_mut(row)
        .zip(pixels.chunks_exact(stride))
    {
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            d.copy_from_slice(s);
            if swap {
                d.swap(0, 2);
            }
            d[3] = 255;
        }
    }
    Ok(image)
}

#[cfg(test)]
mod tests;
