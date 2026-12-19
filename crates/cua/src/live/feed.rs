//! Drain the primary scanout continuously, keeping EGL on one thread.
//! An opt-in rolling window lets the planner inspect recent visual changes.

use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use image::RgbaImage;
use kmscua_proto::Rect;
use kmscua_stream::Stream;

mod timeline;

use super::frame::Clip;
use timeline::Timeline;

type Shot = (u64, RgbaImage, Option<Clip>);

pub(super) struct Feed {
    requests: SyncSender<()>,
    frames: Receiver<Result<Shot>>,
    interrupt: Arc<UnixStream>,
}

impl Feed {
    pub(super) fn open(
        path: &Path,
        opts: &super::Options,
        region: Rect,
        session: String,
    ) -> Result<Self> {
        let fps = opts.fps.unwrap_or(12);
        let timeline = opts
            .lookback
            .map(|secs| Timeline::new(secs, fps, opts.max_side));
        let check = move || -> Result<()> {
            ensure!(super::seat::active()? == session, "active session changed");
            Ok(())
        };
        check()?;
        let path = path.to_owned();
        let (started, ready) = mpsc::sync_channel(1);
        let (requests, rx) = mpsc::sync_channel(1);
        let (tx, frames) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("live-scanout".into())
            .spawn(move || {
                let opened = Stream::open(&path, fps).and_then(|stream| {
                    let interrupt = Arc::new(stream.interrupter()?);
                    Ok((stream, interrupt))
                });
                let (mut stream, interrupt) = match opened {
                    Ok(pair) => pair,
                    Err(e) => {
                        let _ = started.send(Err(e));
                        return;
                    }
                };
                if started.send(Ok(interrupt.clone())).is_err() {
                    return;
                }
                let result = run(
                    region,
                    rx,
                    &tx,
                    || {
                        let (header, image) = stream.next_frame()?;
                        Ok((header.layout_rev, header.region, image, header.captured_us))
                    },
                    check,
                    timeline,
                );
                // End the daemon stream immediately on lock or layout loss,
                // even when the foreground is waiting on model inference.
                let _ = interrupt.shutdown(Shutdown::Both);
                if let Err(e) = result {
                    let _ = tx.send(Err(e));
                }
            })?;
        let interrupt = ready
            .recv()
            .context("scanout thread stopped during startup")??;
        Ok(Self {
            requests,
            frames,
            interrupt,
        })
    }

    pub(super) fn fresh(&self) -> Result<Shot> {
        // If the producer has already stopped, the final message carries its error.
        let _ = self.requests.send(());
        self.frames.recv().context("scanout thread stopped")?
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        // Wake a renderer blocked in recvmsg, even at the lowest frame rate.
        let _ = self.interrupt.shutdown(Shutdown::Both);
    }
}

fn run(
    region: Rect,
    requests: Receiver<()>,
    frames: &SyncSender<Result<Shot>>,
    mut next: impl FnMut() -> Result<(u64, Rect, RgbaImage, u64)>,
    mut check: impl FnMut() -> Result<()>,
    mut timeline: Option<Timeline>,
) -> Result<()> {
    let collect = timeline.is_some();
    let mut checked = None;
    let mut revision = None;
    let mut receive = |publish: bool| -> Result<Shot> {
        let (rev, got, image, at) = next()?;
        ensure!(
            got == region && image.dimensions() == (region.width, region.height),
            "primary scanout no longer matches the selected desktop region"
        );
        ensure!(
            rev != 0 && *revision.get_or_insert(rev) == rev,
            "display layout changed during the live stream"
        );
        let sample = timeline
            .as_ref()
            .map(|t| t.due(at))
            .transpose()?
            .unwrap_or(false);
        // Check the grant before retaining each new historical sample.
        if sample || checked.is_none_or(|last: Instant| last.elapsed() >= Duration::from_secs(1)) {
            check()?;
            checked = Some(Instant::now());
        }
        let mut clip = None;
        if let Some(timeline) = &mut timeline {
            if sample {
                timeline.push(at, &image)?;
            }
            if publish {
                clip = timeline.snapshot();
            }
        }
        Ok((rev, image, clip))
    };
    loop {
        let requested = match requests.try_recv() {
            Ok(()) => true,
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => return Ok(()),
        };
        // The first frame may already be in flight. Its ACK is the only
        // credit for the next capture, so that capture must follow fresh().
        drop(receive(false)?);
        if requested {
            // Fill the first requested window. Never reuse it on a subsequent request.
            let shot = loop {
                let shot = receive(true)?;
                if !collect || shot.2.is_some() {
                    break shot;
                }
            };
            if frames.send(Ok(shot)).is_err() {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGION: Rect = Rect {
        x: -9,
        y: 5,
        width: 1,
        height: 1,
    };

    #[test]
    fn drains_while_idle_then_discards_inflight_frame() -> Result<()> {
        let (request, requests) = mpsc::sync_channel(1);
        let (frames, output) = mpsc::sync_channel(1);
        let mut seq = 0;
        let mut submit = Some(request);
        run(
            REGION,
            requests,
            &frames,
            || {
                seq += 1;
                if seq == 3 {
                    submit.take().unwrap().send(()).unwrap();
                }
                let mut pixel = RgbaImage::new(1, 1);
                pixel.as_mut()[0] = seq;
                Ok((7, REGION, pixel, 0))
            },
            || Ok(()),
            None,
        )?;
        let (rev, got, _) = output.try_recv()??;
        assert_eq!((rev, got.as_raw()[0]), (7, 5));
        assert!(output.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn rejects_changed_layout_or_geometry() {
        for (rev, rect, width) in [
            (1, REGION, 1),
            (2, Rect { x: 0, ..REGION }, 1),
            (2, REGION, 2),
        ] {
            let (request, requests) = mpsc::sync_channel(1);
            let (frames, output) = mpsc::sync_channel(1);
            request.send(()).unwrap();
            drop(request);
            let mut input = [
                (2, REGION, RgbaImage::new(1, 1), 0),
                (rev, rect, RgbaImage::new(width, 1), 0),
            ]
            .into_iter();
            let result = run(
                REGION,
                requests,
                &frames,
                || Ok(input.next().unwrap()),
                || Ok(()),
                None,
            );
            assert!(result.is_err());
            assert!(output.try_recv().is_err());
        }
    }

    #[test]
    fn drop_wakes_the_receive_socket() -> Result<()> {
        use std::io::Read;

        let (_sender, mut receiver) = UnixStream::pair()?;
        receiver.set_read_timeout(Some(Duration::from_secs(1)))?;
        let (requests, _) = mpsc::sync_channel(1);
        let (_, frames) = mpsc::sync_channel(1);
        drop(Feed {
            requests,
            frames,
            interrupt: Arc::new(receiver.try_clone()?),
        });
        assert_eq!(receiver.read(&mut [0])?, 0);
        Ok(())
    }

    #[test]
    fn seat_loss_and_disconnect_abort_without_publishing() {
        for locked in [true, false] {
            let (request, requests) = mpsc::sync_channel(1);
            let (frames, output) = mpsc::sync_channel(1);
            request.send(()).unwrap();
            drop(request);
            let result = run(
                REGION,
                requests,
                &frames,
                || {
                    ensure!(locked, "disconnected");
                    Ok((7, REGION, RgbaImage::new(1, 1), 0))
                },
                || anyhow::bail!("locked"),
                None,
            );
            assert_eq!(
                result.unwrap_err().to_string(),
                if locked { "locked" } else { "disconnected" }
            );
            assert!(output.try_recv().is_err());
        }
    }
}
