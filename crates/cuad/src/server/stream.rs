//! One demand-driven primary-output stream. No socket I/O on the DRM worker.
//! Acknowledging a frame grants one new capture, never a backlog of old ones.

use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kmscua_proto::{write_frame, Header, Rect};
use kmscua_stream::{recv_ack, send_frame, FrameHeader, MAX_FPS};
use libdrmtap::ExportedFrame;

use super::{reply_err, CaptureCmd, Daemon};

pub(super) struct Export {
    pub frame: ExportedFrame,
    pub render_node: Option<String>,
    pub region: Rect,
    pub at: Instant,
    pub layout_rev: u64,
}

impl Daemon {
    pub(super) fn start_stream(&mut self, mut socket: UnixStream, fps: u8) -> Result<()> {
        // A raw descriptor grants continued access to a reusable buffer.
        // Permission to request stills is insufficient to receive one.
        let uid = rustix::net::sockopt::socket_peercred(&socket)?.uid.as_raw();
        if Some(uid) != self.stream_uid {
            return reply_err(
                &mut socket,
                "raw scanout export requires cuad --stream-user USER".into(),
            );
        }
        if !(1..=MAX_FPS).contains(&fps) {
            return reply_err(&mut socket, format!("stream fps must be 1..={MAX_FPS}"));
        }
        if self
            .stream_worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return reply_err(&mut socket, "primary scanout stream already in use".into());
        }
        let tx = self.capture_tx.clone();
        let started = self.started;
        self.stream_worker = Some(std::thread::Builder::new().name("scanout".into()).spawn(
            move || {
                if let Err(e) = serve(socket, fps, tx, started) {
                    log::debug!("scanout stream ended: {e:#}");
                }
            },
        )?);
        Ok(())
    }
}

fn serve(
    mut socket: UnixStream,
    mut fps: u8,
    tx: Sender<CaptureCmd>,
    started: Instant,
) -> Result<()> {
    for seq in 1.. {
        let (reply, rx) = mpsc::channel();
        tx.send(CaptureCmd::Export(reply))
            .context("capture worker gone")?;
        let export = rx
            .recv_timeout(Duration::from_secs(10))
            .context("scanout export timed out")
            .and_then(|result| result);
        if seq == 1 {
            // Only upgrade after the first successful export. In particular
            // a CPU-only capture device should return a regular error header.
            if let Err(e) = &export {
                return reply_err(&mut socket, format!("cannot export primary scanout: {e:#}"));
            }
            let header = Header {
                ok: true,
                error: None,
                data: serde_json::Value::Null,
                bytes: 0,
            };
            write_frame(&mut socket, &serde_json::to_vec(&header)?, &[])?;
        }
        let Export {
            frame,
            render_node,
            region,
            at,
            layout_rev,
        } = export?;
        let header = FrameHeader {
            seq,
            layout_rev,
            captured_us: at.duration_since(started).as_micros() as u64,
            render_node,
            desc: frame.desc,
            region,
        };
        send_frame(&socket, &header, &frame.fd)?;
        drop(frame);
        // The initial request limits the first interval. Subsequent ACKs
        // may lower the rate immediately or raise it for the next frame.
        let requested = recv_ack(&socket)?;
        let period = Duration::from_secs_f64(1.0 / f64::from(fps.min(requested)));
        std::thread::sleep(period.saturating_sub(at.elapsed()));
        fps = requested;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kmscua_proto::read_json_frame;
    use kmscua_stream::{recv_frame, send_ack};

    fn export(rev: u64) -> Export {
        let desc = libdrmtap::DmaBufDesc {
            width: 2,
            height: 1,
            format: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            fb_id: 1,
            num_planes: 1,
            offsets: [0; 4],
            pitches: [8, 0, 0, 0],
            hdr_eotf: 0,
            hdr_max_nits: 0,
        };
        let fd = std::fs::File::open("/dev/null").unwrap().into();
        Export {
            frame: ExportedFrame { desc, fd },
            render_node: None,
            layout_rev: rev,
            region: Rect {
                x: -2,
                y: 0,
                width: 2,
                height: 1,
            },
            at: Instant::now(),
        }
    }

    #[test]
    fn credit_and_layout_follow_capture() {
        let (server, mut client) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || serve(server, 60, tx, Instant::now()));
        let next = || match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            CaptureCmd::Export(reply) => reply,
            _ => unreachable!(),
        };
        next()
            .send(Ok(export(4)))
            .unwrap_or_else(|_| panic!("export receiver closed"));
        let header: Header =
            serde_json::from_slice(&read_json_frame(&mut client).unwrap()).unwrap();
        assert!(header.ok);
        let (first, _) = recv_frame(&client).unwrap();
        assert_eq!((first.seq, first.layout_rev), (1, 4));
        assert!(rx.recv_timeout(Duration::from_millis(40)).is_err());
        send_ack(&client, 60).unwrap();
        next()
            .send(Ok(export(5)))
            .unwrap_or_else(|_| panic!("export receiver closed"));
        let (second, _) = recv_frame(&client).unwrap();
        assert_eq!((second.seq, second.layout_rev), (2, 5));
        drop(client);
        assert!(worker.join().unwrap().is_err());
    }

    #[test]
    fn unavailable_export_replies_without_upgrading() {
        let (server, mut client) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || serve(server, 30, tx, Instant::now()));
        let CaptureCmd::Export(reply) = rx.recv().unwrap() else {
            unreachable!()
        };
        let _ = reply.send(Err(anyhow::anyhow!("no DMA-BUF")));
        let header: Header =
            serde_json::from_slice(&read_json_frame(&mut client).unwrap()).unwrap();
        assert!(!header.ok && header.error.unwrap().contains("no DMA-BUF"));
        worker.join().unwrap().unwrap();
    }
}
