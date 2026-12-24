use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::time::Instant;

use anyhow::{bail, ensure, Context, Result};
use kmscua::Rect;
use memmap2::MmapMut;
use rustix::fs::{fcntl_add_seals, ftruncate, memfd_create, MemfdFlags, SealFlags};
use wayland_client::{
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

pub(crate) fn dispatch<D: 'static>(
    queue: &mut EventQueue<D>,
    state: &mut D,
    deadline: Instant,
    done: impl Fn(&D) -> bool,
) -> Result<()> {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    loop {
        queue.dispatch_pending(state)?;
        if done(state) {
            return Ok(());
        }
        queue.flush()?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let fd = guard.connection_fd();
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        let timeout = Timespec::try_from(deadline.saturating_duration_since(Instant::now()))?;
        ensure!(Instant::now() < deadline && poll(&mut fds, Some(&timeout))? > 0, "Wayland timed out");
        guard.read()?;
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
    let conn = Connection::from_socket(stream)?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let mut state = Capture::default();
    conn.display().get_registry(&qh, ());
    dispatch(&mut queue, &mut state, deadline, |s| {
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
    dispatch(&mut queue, &mut state, deadline, |s| !matches!(s.phase, Phase::Requested))?;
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
    dispatch(&mut queue, &mut state, deadline, |s| !matches!(s.phase, Phase::Offered(..)))?;
    ensure!(matches!(state.phase, Phase::Ready), "private capture failed");
    let pixels = unsafe { MmapMut::map_mut(&fd)? };
    Ok(Frame { pixels, bgra, region: r })
}
