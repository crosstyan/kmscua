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
        region: Rect {
            x: -8,
            y: 0,
            width: 8,
            height: 4,
        },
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
    assert!(recv_frame(&receiver)
        .unwrap_err()
        .to_string()
        .contains("missing"));
    assert!(recv_frame(&receiver)
        .unwrap_err()
        .to_string()
        .contains("ended"));
    Ok(())
}

/// A UnixStream endpoint serves as the fd so we can check for EOF when its
/// last copy closes. Also catches leaks on truncated ancillary messages.
fn reject_and_check_close(bytes: &[u8], count: usize) -> Result<()> {
    let (sender, receiver) = UnixStream::pair()?;
    let (mut observer, fd) = UnixStream::pair()?;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(8))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let rights = vec![fd.as_fd(); count];
    assert!(control.push(SendAncillaryMessage::ScmRights(&rights)));
    sendmsg(
        &sender,
        &[IoSlice::new(bytes)],
        &mut control,
        SendFlags::NOSIGNAL,
    )?;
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
    kmscua_proto::write_frame(&mut valid, &serde_json::to_vec(&frame(1))?, &[])?;
    reject_and_check_close(&valid, 2)?;
    reject_and_check_close(&valid, 8)?;
    reject_and_check_close(&[0xff; 4], 1)?;
    reject_and_check_close(&[1, 0, 0, 0, b'{'], 1)?;
    reject_and_check_close(&[3, 0, 0, 0, b'{'], 1)?;
    Ok(())
}

#[test]
fn failed_render_disconnects_without_ack() -> Result<()> {
    let (mut server, client) = UnixStream::pair()?;
    kmscua_proto::write_frame(&mut server, br#"{"ok":true}"#, &[])?;
    let mut stream = Stream::start(client, 30)?;
    kmscua_proto::read_json_frame(&mut server)?;
    let mut bad = frame(1);
    bad.render_node = Some("/dev/null".into());
    let fd = std::fs::File::open("/dev/null")?;
    send_frame(&server, &bad, &fd.into())?;
    assert!(stream.next_frame().is_err());
    server.set_nonblocking(true)?;
    assert_eq!(server.read(&mut [0])?, 0);
    Ok(())
}

#[test]
fn handshake_and_rate_update() -> Result<()> {
    let (mut server, client) = UnixStream::pair()?;
    kmscua_proto::write_frame(&mut server, br#"{"ok":true}"#, &[])?;
    let mut stream = Stream::start(client, 30)?;
    let command: Request = serde_json::from_slice(&kmscua_proto::read_json_frame(&mut server)?)?;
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
    kmscua_proto::write_frame(&mut server, br#"{"ok":false,"error":"unknown op"}"#, &[])?;
    let err = Stream::start(client, 30).err().unwrap();
    assert!(err.to_string().contains("unknown op"));
    let (mut server, client) = UnixStream::pair()?;
    kmscua_proto::write_frame(&mut server, br#"{"ok":true,"bytes":8}"#, &[])?;
    assert!(Stream::start(client, 30).is_err());
    Ok(())
}

#[test]
fn pixels_respect_padding_and_format() -> Result<()> {
    let data = [1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 0, 0, 0, 0];
    let xr = u32::from_le_bytes(*b"XR24");
    let ab = u32::from_le_bytes(*b"AB24");
    assert_eq!(
        to_rgba(1, 2, 8, xr, &data)?.as_raw(),
        &[3, 2, 1, 255, 7, 6, 5, 255]
    );
    assert_eq!(
        to_rgba(1, 2, 8, ab, &data)?.as_raw(),
        &[1, 2, 3, 255, 5, 6, 7, 255]
    );
    assert!(to_rgba(1, 2, 8, xr, &data[..4]).is_err());
    assert!(to_rgba(2, 1, 4, xr, &data).is_err());
    assert!(to_rgba(1, 2, 8, 0, &data).is_err());
    Ok(())
}
