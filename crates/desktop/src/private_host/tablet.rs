use std::io::ErrorKind;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use serde_json::Value;

use super::paths::set_nonblocking;
use super::procs::{poll_with_stop, StopControl};

#[derive(Debug, Clone, PartialEq)]
pub struct StrokeSample {
    pub time_us: u64,
    pub x: i32,
    pub y: i32,
    pub pressure: f64,
    pub tilt_x: i32,
    pub tilt_y: i32,
}

fn as_strict_i64(v: &Value) -> Option<i64> {
    // serde_json stores integers as i64/u64 and floats as f64; `.as_i64()` rejects floats & bools.
    v.as_i64()
}

pub fn parse_stroke(body: &str, width: u32, height: u32) -> Result<(bool, Vec<StrokeSample>)> {
    let parsed: Value = serde_json::from_str(body).context("invalid pen JSON")?;
    let obj = parsed.as_object().context("pen expects eraser and samples")?;
    ensure!(
        obj.len() == 2 && obj.contains_key("eraser") && obj.contains_key("samples"),
        "pen expects eraser and samples"
    );
    let eraser = obj
        .get("eraser")
        .and_then(Value::as_bool)
        .context("expected a boolean eraser and 1 to 2300 samples")?;
    let raw_samples = obj
        .get("samples")
        .and_then(Value::as_array)
        .context("expected a boolean eraser and 1 to 2300 samples")?;
    ensure!((1..=2300).contains(&raw_samples.len()), "expected a boolean eraser and 1 to 2300 samples");

    let mut samples = Vec::with_capacity(raw_samples.len());
    let mut previous = 0i64;
    for (i, item) in raw_samples.iter().enumerate() {
        let arr = item
            .as_array()
            .filter(|a| a.len() == 6)
            .with_context(|| format!("samples[{i}] must contain time_us, x, y, pressure, tilt_x, tilt_y"))?;
        let (Some(t), Some(x), Some(y), Some(tx), Some(ty)) = (
            as_strict_i64(&arr[0]),
            as_strict_i64(&arr[1]),
            as_strict_i64(&arr[2]),
            as_strict_i64(&arr[4]),
            as_strict_i64(&arr[5]),
        ) else {
            bail!("invalid time, coordinate, pressure or tilt in samples[{i}]");
        };
        let Some(pressure) = arr[3].as_f64() else {
            bail!("invalid time, coordinate, pressure or tilt in samples[{i}]");
        };
        ensure!(
            t >= previous
                && t <= 10_000_000
                && (i > 0 || t == 0)
                && x >= 0
                && (x as u64) < u64::from(width)
                && y >= 0
                && (y as u64) < u64::from(height)
                && pressure.is_finite()
                && (0.0..=1.0).contains(&pressure)
                && (-64..=63).contains(&tx)
                && (-64..=63).contains(&ty),
            "invalid time, coordinate, pressure or tilt in samples[{i}]"
        );
        previous = t;
        samples.push(StrokeSample {
            time_us: t as u64,
            x: x as i32,
            y: y as i32,
            pressure,
            tilt_x: tx as i32,
            tilt_y: ty as i32,
        });
    }
    Ok((eraser, samples))
}

pub struct Tablet {
    channel: OwnedFd,
    width: u32,
    height: u32,
}

impl Tablet {
    pub fn wait_ready(channel: OwnedFd, width: u32, height: u32, stop: &StopControl) -> Result<Self> {
        set_nonblocking(channel.as_fd(), true)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut buf = [0u8; 256];
        loop {
            stop.check_live()?;
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "private tablet initialization timed out");
            let rev = poll_with_stop(
                stop,
                &[(channel.as_fd(), PollFlags::IN)],
                left.min(Duration::from_millis(50)),
            )?;
            stop.check_live()?;
            if rev[0].is_empty() {
                continue;
            }
            let n = unsafe {
                libc::recv(channel.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT)
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                    continue;
                }
                return Err(err).context("receive private tablet ready packet");
            }
            ensure!(&buf[..n as usize] == b"ready", "private tablet did not initialize");
            return Ok(Self { channel, width, height });
        }
    }

    fn send_packet(&self, payload: &[u8], stop: &StopControl, releasing: bool) -> Result<()> {
        let timeout = if releasing { Duration::from_millis(350) } else { Duration::from_secs(2) };
        let deadline = Instant::now() + timeout;

        loop {
            if !releasing {
                stop.check_live()?;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "private tablet write timed out");
            let ready = if releasing {
                let mut fds = [PollFd::new(&self.channel, PollFlags::OUT)];
                let ts = Timespec::try_from(left)?;
                match poll(&mut fds, Some(&ts)) {
                    Ok(_) => !fds[0].revents().is_empty(),
                    Err(rustix::io::Errno::INTR) => false,
                    Err(e) => return Err(std::io::Error::from(e).into()),
                }
            } else {
                let rev = poll_with_stop(
                    stop,
                    &[(self.channel.as_fd(), PollFlags::OUT)],
                    left.min(Duration::from_millis(50)),
                )?;
                stop.check_live()?;
                !rev[0].is_empty()
            };
            if !ready {
                continue;
            }
            let n = unsafe {
                libc::send(
                    self.channel.as_raw_fd(),
                    payload.as_ptr().cast(),
                    payload.len(),
                    libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                    continue;
                }
                return Err(err).context("send private tablet packet");
            }
            break;
        }

        let mut buf = [0u8; 256];
        loop {
            if !releasing {
                stop.check_live()?;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "private tablet ack timed out");
            let ready = if releasing {
                let mut fds = [PollFd::new(&self.channel, PollFlags::IN)];
                let ts = Timespec::try_from(left)?;
                match poll(&mut fds, Some(&ts)) {
                    Ok(_) => !fds[0].revents().is_empty(),
                    Err(rustix::io::Errno::INTR) => false,
                    Err(e) => return Err(std::io::Error::from(e).into()),
                }
            } else {
                let rev = poll_with_stop(
                    stop,
                    &[(self.channel.as_fd(), PollFlags::IN)],
                    left.min(Duration::from_millis(50)),
                )?;
                stop.check_live()?;
                !rev[0].is_empty()
            };
            if !ready {
                continue;
            }
            let n = unsafe {
                libc::recv(self.channel.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT)
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                    continue;
                }
                return Err(err).context("receive private tablet ack");
            }
            ensure!(&buf[..n as usize] == b"ok", "private tablet rejected an event");
            return Ok(());
        }
    }

    pub fn stroke(&self, body: &str, client_fd: BorrowedFd<'_>, stop: &StopControl) -> Result<()> {
        let (eraser, samples) = parse_stroke(body, self.width, self.height)?;
        let wait_until = |target: Instant| -> Result<()> {
            loop {
                stop.check_live()?;
                let left = target.saturating_duration_since(Instant::now());
                // Poll with empty interest on `client_fd` so POLLHUP/POLLERR/POLLNVAL fire on full
                // client disconnect without waking on prior SHUT_WR (POLLRDHUP).
                let rev = poll_with_stop(
                    stop,
                    &[(client_fd, PollFlags::empty())],
                    left.min(Duration::from_millis(50)),
                )?;
                stop.check_live()?;
                if !rev[0].is_empty() {
                    bail!("pen cancelled: client disconnected");
                }
                if Instant::now() >= target {
                    return Ok(());
                }
            }
        };

        let tool = if eraser { "eraser" } else { "pen" };
        let w = f64::from(self.width);
        let h = f64::from(self.height);
        let s0 = &samples[0];
        wait_until(Instant::now())?;
        let res = (|| -> Result<()> {
            self.send_packet(
                format!(
                    "in {tool} {} {} {} {}",
                    f64::from(s0.x) / w,
                    f64::from(s0.y) / h,
                    s0.tilt_x,
                    s0.tilt_y
                )
                .as_bytes(),
                stop,
                false,
            )?;
            wait_until(Instant::now() + Duration::from_millis(30))?;
            self.send_packet(format!("down {}", s0.pressure).as_bytes(), stop, false)?;
            if samples.len() == 1 {
                wait_until(Instant::now() + Duration::from_millis(40))?;
            } else {
                let start = Instant::now() + Duration::from_millis(16);
                for s in &samples[1..] {
                    wait_until(start + Duration::from_micros(s.time_us))?;
                    self.send_packet(
                        format!(
                            "move {} {} {} {} {}",
                            f64::from(s.x) / w,
                            f64::from(s.y) / h,
                            s.pressure,
                            s.tilt_x,
                            s.tilt_y
                        )
                        .as_bytes(),
                        stop,
                        false,
                    )?;
                }
                wait_until(Instant::now() + Duration::from_millis(20))?;
            }
            self.send_packet(b"up", stop, false)?;
            wait_until(Instant::now() + Duration::from_millis(20))?;
            self.send_packet(b"out", stop, false)?;
            wait_until(Instant::now() + Duration::from_millis(35))?;
            Ok(())
        })();
        if res.is_err() {
            let _ = self.send_packet(b"cancel", stop, true);
        }
        res
    }
}
