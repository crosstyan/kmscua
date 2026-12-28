use std::io::ErrorKind;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::time::Instant;

use anyhow::{bail, ensure, Context, Result};
use kmscua::{ImageFormat, Rect};
use kmscua_pixels::{finish, Shot};
use memmap2::MmapMut;
use rustix::fs::{fcntl_add_seals, ftruncate, memfd_create, MemfdFlags, SealFlags};
use wayland_client::{
    backend::WaylandError,
    delegate_noop,
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1 as frame, zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1 as Manager,
};

pub struct Frame {
    pub pixels: MmapMut,
    pub bgra: bool,
    pub region: Rect,
}

impl Frame {
    /// Convert captured SHM pixels into an opaque RGBA `Shot`, swapping BGRA in-place.
    pub fn into_shot(mut self, start: Instant) -> Result<Shot<MmapMut>> {
        for p in self.pixels.chunks_exact_mut(4) {
            if self.bgra {
                p.swap(0, 2);
            }
            p[3] = 255;
        }
        let rgba = image::ImageBuffer::from_raw(self.region.width, self.region.height, self.pixels)
            .context("invalid SHM geometry")?;
        Ok(Shot {
            rgba,
            origin: (self.region.x, self.region.y),
            cursor: None,
            grab_ms: start.elapsed().as_secs_f32() * 1000.0,
        })
    }

    /// Encode this captured frame as a fast PNG capped at `max_bytes`.
    pub fn into_png(self, start: Instant, max_bytes: usize) -> Result<Vec<u8>> {
        let (_, png) = finish(self.into_shot(start)?, None, ImageFormat::Png, None)?;
        ensure!(png.len() <= max_bytes, "encoded PNG exceeded {max_bytes}-byte limit");
        Ok(png)
    }
}

pub(crate) fn flush_with_stop<D: 'static>(
    queue: &mut EventQueue<D>,
    deadline: Instant,
    stop_fd: Option<BorrowedFd<'_>>,
    stop_check: &dyn Fn() -> bool,
) -> Result<()> {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    loop {
        if stop_check() {
            bail!("Wayland operation cancelled: stopping");
        }
        match queue.flush() {
            Ok(()) => return Ok(()),
            Err(WaylandError::Io(ref e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                let left = deadline.saturating_duration_since(Instant::now());
                ensure!(!left.is_zero(), "Wayland flush timed out");
                let conn_fd = queue.as_fd();
                let ts = Timespec::try_from(left)?;
                let ready = if let Some(sfd) = stop_fd {
                    let mut fds = [PollFd::new(&conn_fd, PollFlags::OUT), PollFd::new(&sfd, PollFlags::IN)];
                    poll(&mut fds, Some(&ts))
                } else {
                    let mut fds = [PollFd::new(&conn_fd, PollFlags::OUT)];
                    poll(&mut fds, Some(&ts))
                };
                match ready {
                    Ok(0) => bail!("Wayland flush timed out"),
                    Ok(_) => continue,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(e) => return Err(std::io::Error::from(e).into()),
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(feature = "wayland-keymap")]
pub(crate) fn dispatch<D: 'static>(
    queue: &mut EventQueue<D>,
    state: &mut D,
    deadline: Instant,
    done: impl Fn(&D) -> bool,
) -> Result<()> {
    dispatch_with_stop(queue, state, deadline, None, &|| false, done)
}

pub(crate) fn dispatch_with_stop<D: 'static>(
    queue: &mut EventQueue<D>,
    state: &mut D,
    deadline: Instant,
    stop_fd: Option<BorrowedFd<'_>>,
    stop_check: &dyn Fn() -> bool,
    done: impl Fn(&D) -> bool,
) -> Result<()> {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    loop {
        if stop_check() {
            bail!("Wayland operation cancelled: stopping");
        }
        queue.dispatch_pending(state)?;
        if done(state) {
            return Ok(());
        }
        flush_with_stop(queue, deadline, stop_fd, stop_check)?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            drop(guard);
            bail!("Wayland timed out");
        }
        let fd = guard.connection_fd();
        let ts = Timespec::try_from(left)?;
        let (poll_res, conn_readable) = if let Some(sfd) = stop_fd {
            let mut fds = [PollFd::new(&fd, PollFlags::IN), PollFd::new(&sfd, PollFlags::IN)];
            let r = poll(&mut fds, Some(&ts));
            let c_in = !fds[0].revents().is_empty();
            (r, c_in)
        } else {
            let mut fds = [PollFd::new(&fd, PollFlags::IN)];
            let r = poll(&mut fds, Some(&ts));
            let c_in = !fds[0].revents().is_empty();
            (r, c_in)
        };
        if stop_check() {
            drop(guard);
            bail!("Wayland operation cancelled: stopping");
        }
        match poll_res {
            Ok(0) => {
                drop(guard);
                bail!("Wayland timed out");
            }
            Ok(_) if !conn_readable => {
                drop(guard);
                if stop_check() {
                    bail!("Wayland operation cancelled: stopping");
                }
                continue;
            }
            Ok(_) => match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(ref e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(e) => return Err(e.into()),
            },
            Err(rustix::io::Errno::INTR) => {
                drop(guard);
                continue;
            }
            Err(e) => {
                drop(guard);
                return Err(std::io::Error::from(e).into());
            }
        }
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Requested,
    Offered(wl_shm::Format, u32, u32, u32),
    Ready,
    Failed,
}

#[derive(Default)]
struct Capture {
    output: Option<wl_output::WlOutput>,
    shm: Option<wl_shm::WlShm>,
    manager: Option<Manager>,
    phase: Phase,
}

delegate_noop!(Capture: ignore wl_output::WlOutput);
delegate_noop!(Capture: ignore wl_shm::WlShm);
delegate_noop!(Capture: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Capture: ignore wl_buffer::WlBuffer);
delegate_noop!(Capture: ignore Manager);

impl Dispatch<wl_registry::WlRegistry, ()> for Capture {
    fn event(
        s: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, .. } = event {
            match interface.as_str() {
                "wl_output" => s.output = Some(registry.bind(name, 1, qh, ())),
                "wl_shm" => s.shm = Some(registry.bind(name, 1, qh, ())),
                "zwlr_screencopy_manager_v1" => s.manager = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<frame::ZwlrScreencopyFrameV1, ()> for Capture {
    fn event(
        s: &mut Self,
        _: &frame::ZwlrScreencopyFrameV1,
        event: frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(s.phase, Phase::Failed) {
            return;
        }
        s.phase = match event {
            frame::Event::Buffer { format: WEnum::Value(format), width, height, stride } => {
                Phase::Offered(format, width, height, stride)
            }
            frame::Event::Flags { flags: WEnum::Value(flags) } if flags.is_empty() => return,
            frame::Event::Ready { .. } => Phase::Ready,
            _ => Phase::Failed,
        }
    }
}

pub(crate) fn capture(stream: UnixStream, r: Rect, cursor: bool, deadline: Instant) -> Result<Frame> {
    capture_with_stop(stream, r, cursor, deadline, None, &|| false)
}

pub(crate) fn capture_with_stop(
    stream: UnixStream,
    r: Rect,
    cursor: bool,
    deadline: Instant,
    stop_fd: Option<BorrowedFd<'_>>,
    stop_check: &dyn Fn() -> bool,
) -> Result<Frame> {
    let conn = Connection::from_socket(stream)?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let mut state = Capture::default();
    conn.display().get_registry(&qh, ());
    dispatch_with_stop(&mut queue, &mut state, deadline, stop_fd, stop_check, |s| {
        s.output.is_some() && s.manager.is_some() && s.shm.is_some()
    })?;
    let manager = state.manager.take().context("no screencopy manager")?;
    let output = state.output.take().context("no private output")?;
    let shm = state.shm.take().context("no SHM interface")?;
    let frame = manager.capture_output_region(
        cursor as i32,
        &output,
        r.x,
        r.y,
        r.width as i32,
        r.height as i32,
        &qh,
        (),
    );
    dispatch_with_stop(&mut queue, &mut state, deadline, stop_fd, stop_check, |s| {
        !matches!(s.phase, Phase::Requested)
    })?;
    let Phase::Offered(format, w, h, stride) = state.phase else { bail!("no private SHM frame") };
    ensure!((w, h, stride) == (r.width, r.height, r.width * 4), "private geometry changed");
    let bgra = match format {
        wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888 => true,
        wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 => false,
        _ => bail!("unsupported private SHM format {format:?}"),
    };
    let size = stride * h;
    let fd = memfd_create("cua-frame", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)?;
    ftruncate(&fd, size.into())?;
    fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL)?;
    let pool = shm.create_pool(fd.as_fd(), size as i32, &qh, ());
    let buffer = pool.create_buffer(0, w as i32, h as i32, stride as i32, format, &qh, ());
    frame.copy(&buffer);
    dispatch_with_stop(&mut queue, &mut state, deadline, stop_fd, stop_check, |s| {
        !matches!(s.phase, Phase::Offered(..))
    })?;
    ensure!(matches!(state.phase, Phase::Ready), "private capture failed");
    let pixels = unsafe { MmapMut::map_mut(&fd)? };
    Ok(Frame { pixels, bgra, region: r })
}
