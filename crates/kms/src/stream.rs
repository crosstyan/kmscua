use std::io::{IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;

use anyhow::{bail, ensure, Context, Result};
use crate::{Header, Rect, Request};
use rustix::io::retry_on_intr;
use rustix::net::{
    recvmsg, sendmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
};
use serde::{Deserialize, Serialize};

const MAX_HEADER: usize = 4096;
pub const MAX_FPS: u8 = 60;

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

impl DmaBufDesc {
    pub fn plane_bytes(&self) -> Result<usize, &'static str> {
        const MAX_DIM: u32 = 32768;
        const MAX_BYTES: u64 = 7680 * 4320 * 4;
        let bpp = match &self.format.to_le_bytes() {
            b"XR24" | b"AR24" | b"XB24" | b"AB24" | b"XR30" | b"AR30" | b"XB30" | b"AB30" => 4,
            b"XR48" | b"AR48" | b"XB48" | b"AB48" | b"XR4H" | b"AR4H" | b"XB4H" | b"AB4H" => 8,
            _ => return Err("unsupported DMA-BUF fourcc"),
        };
        let bytes = u64::from(self.pitches[0]) * u64::from(self.height);
        if !(1..=MAX_DIM).contains(&self.width)
            || !(1..=MAX_DIM).contains(&self.height)
            || self.pitches[0] < self.width * bpp
            || self.pitches[0] & 3 != 0
            || bytes > MAX_BYTES
            || !(1..=4).contains(&self.num_planes)
        {
            return Err("invalid DMA-BUF geometry");
        }
        Ok(bytes as usize)
    }
}

#[derive(Debug)]
pub struct Pixels<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32,
    pub data: &'a [u8],
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FrameHeader {
    pub seq: u64,
    pub layout_rev: u64,
    pub captured_us: u64,
    pub render_node: Option<String>,
    pub desc: DmaBufDesc,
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
    socket
        .write_all(&bytes[sent..])
        .context("finish stream frame")
}

pub fn recv_frame(mut socket: &UnixStream) -> Result<(FrameHeader, OwnedFd)> {
    let mut len = [0; 4];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut data = [IoSliceMut::new(&mut len)];
    let msg = retry_on_intr(|| recvmsg(socket, &mut data, &mut control, RecvFlags::CMSG_CLOEXEC))
        .context("receive stream frame")?;
    ensure!(msg.bytes > 0, "stream ended");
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
    let fd = fd.context("missing scanout fd")?;
    socket.read_exact(&mut len[msg.bytes..])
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

pub struct Stream {
    socket: UnixStream,
    fps: u8,
}

impl Stream {
    pub(super) fn start(mut socket: UnixStream, fps: u8) -> Result<Self> {
        ensure!(
            (1..=MAX_FPS).contains(&fps),
            "invalid requested frame rate {fps}"
        );
        let json = serde_json::to_vec(&Request::Stream { fps })?;
        crate::write_frame(&mut socket, &json, &[])?;
        let reply: Header = serde_json::from_slice(&crate::read_json_frame(&mut socket)?)?;
        if !reply.ok {
            bail!(
                "cuad stream: {}",
                reply.error.as_deref().unwrap_or("request rejected")
            );
        }
        ensure!(reply.bytes == 0, "unexpected payload in stream handshake");
        Ok(Self { socket, fps })
    }

    pub fn set_fps(&mut self, fps: u8) {
        self.fps = fps.clamp(1, MAX_FPS);
    }

    pub fn next_frame(&mut self) -> Result<Frame<'_>> {
        let (header, fd) = recv_frame(&self.socket).inspect_err(|_| self.close())?;
        Ok(Frame { header, fd, stream: Some(self) })
    }

    fn close(&self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}

#[must_use = "finish GPU or encoder access before acknowledging this frame"]
pub struct Frame<'a> {
    pub header: FrameHeader,
    fd: OwnedFd,
    stream: Option<&'a mut Stream>,
}

impl AsFd for Frame<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Frame<'_> {
    pub fn ack(mut self) -> Result<()> {
        let stream = self.stream.take().unwrap();
        send_ack(&stream.socket, stream.fps).inspect_err(|_| stream.close())
    }
}

impl Drop for Frame<'_> {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            stream.close();
        }
    }
}

#[cfg(feature = "linear")]
mod linear;

#[cfg(test)]
mod tests;
