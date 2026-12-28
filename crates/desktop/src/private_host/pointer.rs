use std::path::PathBuf;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use wayland_client::{
    delegate_noop,
    protocol::{wl_callback, wl_pointer, wl_registry},
    Connection, Dispatch, EventQueue, QueueHandle,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 as Manager,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1 as VirtualPointer,
};

use crate::screencopy::dispatch_with_stop;

use super::procs::StopControl;
use super::server::connect_unix_interruptible;

const BTN_LEFT: u32 = 272;
const BTN_RIGHT: u32 = 273;
const BTN_MIDDLE: u32 = 274;

fn parse_button(name: &str) -> Result<u32> {
    match name {
        "left" => Ok(BTN_LEFT),
        "right" => Ok(BTN_RIGHT),
        "middle" => Ok(BTN_MIDDLE),
        _ => bail!("expected left|middle|right"),
    }
}

#[derive(Default)]
struct PointerState {
    manager: Option<Manager>,
    sync_done: bool,
}

delegate_noop!(PointerState: ignore Manager);
delegate_noop!(PointerState: ignore VirtualPointer);

impl Dispatch<wl_registry::WlRegistry, ()> for PointerState {
    fn event(
        s: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, .. } = event {
            if interface == "zwlr_virtual_pointer_manager_v1" && s.manager.is_none() {
                s.manager = Some(registry.bind(name, 1, qh, ()));
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for PointerState {
    fn event(
        s: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            s.sync_done = true;
        }
    }
}

enum PointerCmd {
    Move { x: i32, y: i32 },
    Click { x: i32, y: i32, button: String, count: u32 },
    Drag { x: i32, y: i32, end_x: i32, end_y: i32, button: String },
    Scroll { x: i32, y: i32, dx: i32, dy: i32 },
    Shutdown,
}

struct Worker {
    conn: Connection,
    queue: EventQueue<PointerState>,
    state: PointerState,
    _manager: Manager,
    pointer: VirtualPointer,
    width: u32,
    height: u32,
    t0: Instant,
    stop: StopControl,
}

impl Worker {
    fn connect(wayland_display: PathBuf, width: u32, height: u32, stop: StopControl) -> Result<Self> {
        stop.check_live()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let stream = connect_unix_interruptible(&wayland_display, deadline, Some(&stop), "private display")?;
        let conn = Connection::from_socket(stream).context("wrap private Wayland socket")?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = PointerState::default();
        conn.display().get_registry(&qh, ());
        let _cb = conn.display().sync(&qh, ());
        let wake = stop.wake_fd();
        dispatch_with_stop(&mut queue, &mut state, deadline, Some(wake), &|| stop.is_stopping(), |s| {
            s.sync_done
        })?;
        let manager = state.manager.take().context("private compositor has no virtual pointer manager")?;
        let pointer = manager.create_virtual_pointer(None, &qh, ());
        let mut worker =
            Self { conn, queue, state, _manager: manager, pointer, width, height, t0: Instant::now(), stop };
        worker.sync(false)?;
        Ok(worker)
    }

    fn now_ms(&self) -> u32 {
        (self.t0.elapsed().as_millis() & 0xFFFF_FFFF) as u32
    }

    fn sync(&mut self, releasing: bool) -> Result<()> {
        let timeout = if releasing { Duration::from_millis(350) } else { Duration::from_secs(2) };
        let deadline = Instant::now() + timeout;
        self.state.sync_done = false;
        let qh = self.queue.handle();
        let _cb = self.conn.display().sync(&qh, ());
        if releasing {
            dispatch_with_stop(&mut self.queue, &mut self.state, deadline, None, &|| false, |s| s.sync_done)
        } else {
            let stop = self.stop.clone();
            let wake = stop.wake_fd();
            dispatch_with_stop(
                &mut self.queue,
                &mut self.state,
                deadline,
                Some(wake),
                &|| stop.is_stopping(),
                |s| s.sync_done,
            )
        }
    }

    fn check_point(&self, x: i32, y: i32) -> Result<()> {
        ensure!(
            x >= 0 && y >= 0 && (x as u32) < self.width && (y as u32) < self.height,
            "point outside private desktop"
        );
        Ok(())
    }

    fn do_move(&mut self, x: i32, y: i32) -> Result<()> {
        self.stop.check_live()?;
        self.check_point(x, y)?;
        let ms = self.now_ms();
        self.pointer.motion_absolute(ms, x as u32, y as u32, self.width, self.height);
        self.pointer.frame();
        self.sync(false)
    }

    fn do_button(&mut self, code: u32, pressed: bool, releasing: bool) -> Result<()> {
        if !releasing {
            self.stop.check_live()?;
        }
        let ms = self.now_ms();
        let state =
            if pressed { wl_pointer::ButtonState::Pressed } else { wl_pointer::ButtonState::Released };
        self.pointer.button(ms, code, state);
        self.pointer.frame();
        self.sync(releasing)
    }

    fn do_click(&mut self, x: i32, y: i32, button: &str, count: u32) -> Result<()> {
        self.stop.check_live()?;
        let code = parse_button(button)?;
        ensure!((1..=3).contains(&count), "expected left|middle|right and 1..3 clicks");
        self.do_move(x, y)?;
        for _ in 0..count {
            self.stop.check_live()?;
            self.do_button(code, true, false)?;
            self.do_button(code, false, true)?;
        }
        Ok(())
    }

    fn do_drag(&mut self, x: i32, y: i32, end_x: i32, end_y: i32, button: &str) -> Result<()> {
        self.stop.check_live()?;
        let code = parse_button(button)?;
        self.check_point(end_x, end_y)?;
        self.do_move(x, y)?;
        self.do_button(code, true, false)?;
        let res = (|| -> Result<()> {
            for i in 1..=16 {
                self.stop.wait_interruptible(Duration::from_millis(8))?;
                let mx = x + (end_x - x) * i / 16;
                let my = y + (end_y - y) * i / 16;
                self.do_move(mx, my)?;
            }
            Ok(())
        })();
        let release = self.do_button(code, false, true);
        res.and(release)
    }

    fn do_scroll(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> Result<()> {
        self.stop.check_live()?;
        ensure!(dx.abs().max(dy.abs()) <= 100, "scroll exceeds 100 detents");
        self.do_move(x, y)?;
        for (axis, steps) in
            [(wl_pointer::Axis::VerticalScroll, dy), (wl_pointer::Axis::HorizontalScroll, dx)]
        {
            if steps != 0 {
                self.stop.check_live()?;
                let ms = self.now_ms();
                // wayland-client converts `f64` to wl_fixed_t internally (scaling by 256).
                self.pointer.axis_discrete(ms, axis, 15.0 * (steps as f64), steps);
                self.pointer.frame();
                self.sync(false)?;
            }
        }
        Ok(())
    }
}

/// Persistent Wayland virtual pointer running on a dedicated connection thread.
pub struct Pointer {
    tx: mpsc::SyncSender<(PointerCmd, mpsc::SyncSender<Result<()>>)>,
    handle: Option<JoinHandle<()>>,
}

impl Pointer {
    pub fn connect(wayland_display: PathBuf, width: u32, height: u32, stop: StopControl) -> Result<Self> {
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<()>>(1);
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<(PointerCmd, mpsc::SyncSender<Result<()>>)>(4);
        let handle = thread::Builder::new()
            .name("kmscua-pointer".into())
            .spawn(move || {
                let mut worker = match Worker::connect(wayland_display, width, height, stop) {
                    Ok(w) => {
                        let _ = init_tx.send(Ok(()));
                        w
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };
                while let Ok((cmd, reply_tx)) = cmd_rx.recv() {
                    match cmd {
                        PointerCmd::Shutdown => {
                            worker.pointer.destroy();
                            worker._manager.destroy();
                            let _ = worker.queue.flush();
                            let _ = reply_tx.send(Ok(()));
                            break;
                        }
                        PointerCmd::Move { x, y } => {
                            let _ = reply_tx.send(worker.do_move(x, y));
                        }
                        PointerCmd::Click { x, y, button, count } => {
                            let _ = reply_tx.send(worker.do_click(x, y, &button, count));
                        }
                        PointerCmd::Drag { x, y, end_x, end_y, button } => {
                            let _ = reply_tx.send(worker.do_drag(x, y, end_x, end_y, &button));
                        }
                        PointerCmd::Scroll { x, y, dx, dy } => {
                            let _ = reply_tx.send(worker.do_scroll(x, y, dx, dy));
                        }
                    }
                }
            })
            .context("spawn pointer thread")?;
        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self { tx: cmd_tx, handle: Some(handle) }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                bail!("pointer thread exited during initialization")
            }
        }
    }

    fn send_cmd(&self, cmd: PointerCmd) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx.send((cmd, reply_tx)).map_err(|_| anyhow::anyhow!("pointer worker disconnected"))?;
        reply_rx.recv().map_err(|_| anyhow::anyhow!("pointer worker dropped reply"))?
    }

    pub fn move_to(&self, x: i32, y: i32) -> Result<()> {
        self.send_cmd(PointerCmd::Move { x, y })
    }

    pub fn click(&self, x: i32, y: i32, button: &str, count: u32) -> Result<()> {
        self.send_cmd(PointerCmd::Click { x, y, button: button.to_owned(), count })
    }

    pub fn drag(&self, x: i32, y: i32, end_x: i32, end_y: i32, button: &str) -> Result<()> {
        self.send_cmd(PointerCmd::Drag { x, y, end_x, end_y, button: button.to_owned() })
    }

    pub fn scroll(&self, x: i32, y: i32, dx: i32, dy: i32) -> Result<()> {
        self.send_cmd(PointerCmd::Scroll { x, y, dx, dy })
    }
}

impl Drop for Pointer {
    fn drop(&mut self) {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self.tx.send((PointerCmd::Shutdown, reply_tx)).is_ok() {
            let _ = reply_rx.recv_timeout(Duration::from_millis(250));
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
