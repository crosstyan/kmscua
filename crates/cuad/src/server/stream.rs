use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kmscua::{write_frame, Header, Rect};
use kmscua::stream::{recv_ack, send_frame, FrameHeader, MAX_FPS};
use libdrmtap::ExportedFrame;

use super::{reply_err, CaptureCmd};

const MAX_STREAMS: usize = 4;

pub(super) struct Export {
    pub frame: ExportedFrame,
    pub render_node: Option<String>,
    pub region: Rect,
    pub at: Instant,
    pub layout_rev: u64,
}

pub(super) struct Streams {
    uid: Option<u32>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl Streams {
    pub fn new(uid: Option<u32>) -> Self {
        Self { uid, workers: Vec::new() }
    }

    pub fn start(&mut self, mut socket: UnixStream, fps: u8, tx: &Sender<CaptureCmd>, started: Instant) -> Result<()> {
        let uid = rustix::net::sockopt::socket_peercred(&socket)?.uid.as_raw();
        if Some(uid) != self.uid {
            return reply_err(
                &mut socket,
                "raw scanout export requires cuad --stream-user USER".into(),
            );
        }
        if !(1..=MAX_FPS).contains(&fps) {
            return reply_err(&mut socket, format!("stream fps must be 1..={MAX_FPS}"));
        }
        self.workers.retain(|worker| !worker.is_finished());
        if self.workers.len() >= MAX_STREAMS {
            return reply_err(&mut socket, "scanout stream limit reached".into());
        }
        let tx = tx.clone();
        self.workers.push(std::thread::Builder::new().name("scanout".into()).spawn(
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
    use kmscua::read_json_frame;
    use kmscua::stream::{recv_frame, send_ack};

    fn export(rev: u64) -> Export {
        let desc = kmscua::stream::DmaBufDesc {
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
    fn independent_credit_and_bounded_subscriptions() -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        let connect = |streams: &mut Streams| -> Result<(Header, UnixStream)> {
            let (server, mut client) = UnixStream::pair()?;
            client.set_read_timeout(Some(Duration::from_secs(2)))?;
            streams.start(server, 60, &tx, started)?;
            let header = serde_json::from_slice(&read_json_frame(&mut client)?)?;
            Ok((header, client))
        };
        let mut streams = Streams::new(None);
        assert!(!connect(&mut streams)?.0.ok);
        assert!(rx.try_recv().is_err());
        streams.uid = Some(rustix::net::sockopt::socket_peercred(UnixStream::pair()?.0)?.uid.as_raw());
        let producer = std::thread::spawn(move || {
            for rev in 1..=MAX_STREAMS as u64+1 {
                let CaptureCmd::Export(reply) = rx.recv_timeout(Duration::from_secs(2)).unwrap() else { panic!() };
                assert!(reply.send(Ok(export(rev))).is_ok());
            }
            assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        });
        let mut clients = Vec::new();
        for rev in 1..=MAX_STREAMS as u64 {
            let (header, client) = connect(&mut streams)?;
            assert!(header.ok);
            let (frame, _) = recv_frame(&client)?;
            assert_eq!((frame.seq, frame.layout_rev), (1, rev));
            clients.push(client);
        }
        assert!(!connect(&mut streams)?.0.ok);
        send_ack(&clients[1], 60)?;
        let (frame, _) = recv_frame(&clients[1])?;
        assert_eq!((frame.seq, frame.layout_rev), (2, MAX_STREAMS as u64+1));
        producer.join().unwrap();
        drop(clients);
        for worker in streams.workers { worker.join().unwrap(); }
        Ok(())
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
