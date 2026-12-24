use super::*;
use rustix::io::{fcntl_getfd, FdFlags};

fn frame(seq: u64) -> FrameHeader {
    FrameHeader {
        seq,
        layout_rev: 9,
        captured_us: 42,
        render_node: Some("/dev/dri/renderD128".into()),
        desc: DmaBufDesc {
            width: 8,
            height: 4,
            format: u32::from_le_bytes(*b"XR24"),
            modifier: u64::MAX,
            fb_id: 2,
            num_planes: 1,
            pitches: [32, 0, 0, 0],
            offsets: [0; 4],
            hdr_eotf: 0,
            hdr_max_nits: 0,
        },
        region: Rect { x: -8, y: 0, width: 8, height: 4 },
    }
}

#[test]
fn fresh_fd_for_reused_fb_id() -> Result<()> {
    let (sender, receiver) = UnixStream::pair()?;
    for index in 1..=2 {
        let (mut source, fd) = UnixStream::pair()?;
        source.write_all(&[index])?;
        send_frame(&sender, &frame(index.into()), &fd.into())?;
    }
    for index in 1..=2 {
        let (header, fd) = recv_frame(&receiver)?;
        assert_eq!(header, frame(index.into()));
        assert!(fcntl_getfd(&fd)?.contains(FdFlags::CLOEXEC));
        let mut byte = [0];
        UnixStream::from(fd).read_exact(&mut byte)?;
        assert_eq!(byte, [index]);
    }
    Ok(())
}

#[test]
fn missing_fd_or_unexpected_eof() -> Result<()> {
    let (mut sender, receiver) = UnixStream::pair()?;
    sender.write_all(&[0])?;
    drop(sender);
    assert!(recv_frame(&receiver).unwrap_err().to_string().contains("missing"));
    assert!(recv_frame(&receiver).unwrap_err().to_string().contains("ended"));
    Ok(())
}

fn reject_and_check_close(bytes: &[u8], count: usize) -> Result<()> {
    let (sender, receiver) = UnixStream::pair()?;
    let (mut observer, fd) = UnixStream::pair()?;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(8))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let rights = vec![fd.as_fd(); count];
    assert!(control.push(SendAncillaryMessage::ScmRights(&rights)));
    sendmsg(&sender, &[IoSlice::new(bytes)], &mut control, SendFlags::NOSIGNAL)?;
    drop(sender);
    drop(fd);
    assert!(recv_frame(&receiver).is_err());
    observer.set_nonblocking(true)?;
    assert_eq!(observer.read(&mut [0])?, 0);
    Ok(())
}

#[test]
fn bad_frames_close_all_fds() -> Result<()> {
    let mut valid = Vec::new();
    crate::write_frame(&mut valid, &serde_json::to_vec(&frame(1))?, &[])?;
    reject_and_check_close(&valid, 2)?;
    reject_and_check_close(&valid, 8)?;
    reject_and_check_close(&[0xff; 4], 1)?;
    reject_and_check_close(&[1, 0, 0, 0, b'{'], 1)?;
    reject_and_check_close(&[3, 0, 0, 0, b'{'], 1)?;
    Ok(())
}

#[test]
fn oversized_metadata_sends_nothing() -> Result<()> {
    let (server, client) = UnixStream::pair()?;
    let fd = std::fs::File::open("/dev/null")?.into();
    let mut huge = frame(1);
    huge.render_node = Some("x".repeat(MAX_HEADER));
    assert!(send_frame(&server, &huge, &fd).is_err());
    send_frame(&server, &frame(2), &fd)?;
    assert_eq!(recv_frame(&client)?.0, frame(2));
    Ok(())
}

#[test]
fn abandoned_frame_disconnects_without_ack() -> Result<()> {
    let (mut server, client) = UnixStream::pair()?;
    crate::write_frame(&mut server, br#"{"ok":true}"#, &[])?;
    let mut stream = Stream::start(client, 30)?;
    crate::read_json_frame(&mut server)?;
    let fd = std::fs::File::open("/dev/null")?;
    send_frame(&server, &frame(1), &fd.into())?;
    drop(stream.next_frame()?);
    server.set_nonblocking(true)?;
    assert_eq!(server.read(&mut [0])?, 0);
    Ok(())
}

#[test]
fn handshake_and_rate_update() -> Result<()> {
    let (mut server, client) = UnixStream::pair()?;
    crate::write_frame(&mut server, br#"{"ok":true}"#, &[])?;
    let mut stream = Stream::start(client, 30)?;
    let command: Request = serde_json::from_slice(&crate::read_json_frame(&mut server)?)?;
    assert!(matches!(command, Request::Stream { fps: 30 }));
    stream.set_fps(12);
    send_ack(&stream.socket, stream.fps)?;
    assert_eq!(recv_ack(&server)?, 12);
    assert!(send_ack(&stream.socket, 0).is_err());
    stream.socket.write_all(&[61])?;
    assert!(recv_ack(&server).is_err());
    Ok(())
}

#[test]
fn older_daemons_and_unexpected_handshake_payloads() -> Result<()> {
    let (mut server, client) = UnixStream::pair()?;
    crate::write_frame(&mut server, br#"{"ok":false,"error":"unknown op"}"#, &[])?;
    let err = Stream::start(client, 30).err().unwrap();
    assert!(err.to_string().contains("unknown op"));
    let (mut server, client) = UnixStream::pair()?;
    crate::write_frame(&mut server, br#"{"ok":true,"bytes":8}"#, &[])?;
    assert!(Stream::start(client, 30).is_err());
    Ok(())
}

#[test]
fn consumer_borrows_the_original_buffer_until_ack() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let (mut server, client) = UnixStream::pair()?;
    crate::write_frame(&mut server, br#"{"ok":true}"#, &[])?;
    let mut stream = Stream::start(client, 30)?;
    crate::read_json_frame(&mut server)?;
    server.set_nonblocking(true)?;
    for seq in 1..=2 {
        let file = std::fs::File::from(OwnedFd::from(UnixStream::pair()?.0));
        let meta = file.metadata()?;
        send_frame(&server, &frame(seq), &file.into())?;
        let current = stream.next_frame()?;
        assert_eq!(current.header, frame(seq));
        let got = std::fs::File::from(current.as_fd().try_clone_to_owned()?).metadata()?;
        assert_eq!((meta.dev(), meta.ino()), (got.dev(), got.ino()));
        assert_eq!(server.read(&mut [0]).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        current.ack()?;
        assert_eq!(recv_ack(&server)?, 30);
    }
    Ok(())
}

#[cfg(feature = "linear")]
#[test]
fn linear_requires_a_complete_supported_dma_buf() -> Result<()> {
    use rustix::fs::{ftruncate, memfd_create, MemfdFlags};
    let (server, socket) = UnixStream::pair()?;
    let mut stream = Stream { socket, fps: 24 };
    let fd = memfd_create("fixture", MemfdFlags::CLOEXEC)?;
    ftruncate(&fd, 128)?;
    send_frame(&server, &frame(1), &fd)?;
    let mut f = stream.next_frame()?;
    let linear = DmaBufDesc { modifier: 0, ..f.header.desc };
    for desc in [
        f.header.desc,
        DmaBufDesc { hdr_eotf: 1, ..linear },
        DmaBufDesc { num_planes: 2, ..linear },
        DmaBufDesc { format: u32::from_le_bytes(*b"XR48"), ..linear },
    ] {
        f.header.desc = desc;
        assert!(f.with_linear(|_| unreachable!())?.is_none());
    }
    f.header.desc = DmaBufDesc { offsets: [4; 4], ..linear };
    assert!(f.with_linear(|_| ()).unwrap_err().to_string().contains("short DMA-BUF"));
    f.header.desc = linear;
    assert!(f.with_linear(|_| ()).unwrap_err().to_string().contains("begin DMA-BUF read"));
    Ok(())
}

#[cfg(feature = "linear")]
#[test]
#[ignore = "requires /dev/udmabuf"]
fn linear_dma_buf_reads_the_shared_plane_at_its_offset() -> Result<()> {
    use rustix::fs::{fcntl_add_seals, ftruncate, memfd_create, MemfdFlags, SealFlags};
    use std::os::fd::{AsRawFd, FromRawFd};
    #[repr(C)]
    struct Create {
        memfd: u32,
        flags: u32,
        offset: u64,
        size: u64,
    }
    let memory = memfd_create("pixels", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)?;
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    ftruncate(&memory, size)?;
    fcntl_add_seals(&memory, SealFlags::SHRINK | SealFlags::GROW)?;
    let device = std::fs::OpenOptions::new().read(true).write(true).open("/dev/udmabuf")?;
    let create = Create { memfd: memory.as_raw_fd() as u32, flags: 1, offset: 0, size };
    let raw = unsafe { libc::ioctl(device.as_raw_fd(), libc::_IOW::<Create>(b'u' as _, 0x42), &create) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let dma = unsafe { OwnedFd::from_raw_fd(raw) };
    let (server, socket) = UnixStream::pair()?;
    let mut stream = Stream { socket, fps: 24 };
    for (seq, format) in [(1, *b"XR24"), (2, *b"XB30")] {
        let mut header = frame(seq);
        header.desc.format = u32::from_le_bytes(format);
        header.desc.modifier = 0;
        header.desc.offsets[0] = 64;
        header.desc.pitches[0] = 40;
        send_frame(&server, &header, &dma)?;
        let f = stream.next_frame()?;
        rustix::io::pwrite(&memory, &format, 64)?;
        let len = f.with_linear(|pixels| {
            assert_eq!(pixels.format, header.desc.format);
            assert_eq!((pixels.width, pixels.height, pixels.stride), (8, 4, 40));
            assert_eq!(&pixels.data[..4], &format);
            pixels.data.len()
        })?;
        assert_eq!(len, Some(160));
        f.ack()?;
        assert_eq!(recv_ack(&server)?, 24);
    }
    Ok(())
}
