use std::collections::HashSet;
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
    completed_syncs: HashSet<u64>,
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

impl Dispatch<wl_callback::WlCallback, u64> for PointerState {
    fn event(
        s: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        token: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            s.completed_syncs.insert(*token);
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

struct ActiveConn {
    conn: Connection,
    queue: EventQueue<PointerState>,
    state: PointerState,
    manager: Manager,
    pointer: VirtualPointer,
}

struct Worker {
    active: Option<ActiveConn>,
    next_sync_id: u64,
    width: u32,
    height: u32,
    normal_timeout: Duration,
    release_timeout: Duration,
    t0: Instant,
    stop: StopControl,
}

impl Worker {
    fn connect(
        wayland_display: PathBuf,
        width: u32,
        height: u32,
        normal_timeout: Duration,
        release_timeout: Duration,
        stop: StopControl,
    ) -> Result<Self> {
        stop.check_live()?;
        let deadline = Instant::now() + normal_timeout;
        let stream = connect_unix_interruptible(&wayland_display, deadline, Some(&stop), "private display")?;
        let conn = Connection::from_socket(stream).context("wrap private Wayland socket")?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = PointerState::default();
        conn.display().get_registry(&qh, ());
        let init_token = 1u64;
        let _cb = conn.display().sync(&qh, init_token);
        let stop_fds = stop.poll_stop_fds();
        dispatch_with_stop(&mut queue, &mut state, deadline, &stop_fds, &|| stop.is_stopping(), |s| {
            s.completed_syncs.contains(&init_token)
        })?;
        state.completed_syncs.remove(&init_token);
        let manager = state.manager.take().context("private compositor has no virtual pointer manager")?;
        let pointer = manager.create_virtual_pointer(None, &qh, ());
        let mut worker = Self {
            active: Some(ActiveConn { conn, queue, state, manager, pointer }),
            next_sync_id: init_token,
            width,
            height,
            normal_timeout,
            release_timeout,
            t0: Instant::now(),
            stop,
        };
        worker.sync(false)?;
        Ok(worker)
    }

    fn now_ms(&self) -> u32 {
        (self.t0.elapsed().as_millis() & 0xFFFF_FFFF) as u32
    }

    fn ensure_active(&self) -> Result<()> {
        ensure!(self.active.is_some(), "virtual pointer disconnected after unconfirmed button release");
        Ok(())
    }

    fn retire(&mut self) {
        if let Some(active) = self.active.take() {
            active.pointer.destroy();
            active.manager.destroy();
            let _ = active.queue.flush();
            // Dropping `active.conn` closes the Wayland client socket so Sway releases any stuck button.
            drop(active);
        }
    }

    fn sync(&mut self, releasing: bool) -> Result<()> {
        self.ensure_active()?;
        let timeout = if releasing { self.release_timeout } else { self.normal_timeout };
        let deadline = Instant::now() + timeout;
        self.next_sync_id = self.next_sync_id.wrapping_add(1).max(1);
        let token = self.next_sync_id;
        let active = self.active.as_mut().expect("checked active");
        let qh = active.queue.handle();
        let _cb = active.conn.display().sync(&qh, token);
        let res = if releasing {
            dispatch_with_stop(&mut active.queue, &mut active.state, deadline, &[], &|| false, |s| {
                s.completed_syncs.contains(&token)
            })
        } else {
            let stop = self.stop.clone();
            let stop_fds = stop.poll_stop_fds();
            dispatch_with_stop(
                &mut active.queue,
                &mut active.state,
                deadline,
                &stop_fds,
                &|| stop.is_stopping(),
                |s| s.completed_syncs.contains(&token),
            )
        };
        if res.is_ok() {
            active.state.completed_syncs.retain(|&id| id > token);
        }
        res
    }

    fn check_point(&self, x: i32, y: i32) -> Result<()> {
        ensure!(
            x >= 0 && y >= 0 && (x as u32) < self.width && (y as u32) < self.height,
            "point outside private desktop"
        );
        Ok(())
    }

    fn do_move(&mut self, x: i32, y: i32) -> Result<()> {
        self.ensure_active()?;
        self.stop.check_live()?;
        self.check_point(x, y)?;
        let ms = self.now_ms();
        let active = self.active.as_mut().expect("checked active");
        active.pointer.motion_absolute(ms, x as u32, y as u32, self.width, self.height);
        active.pointer.frame();
        self.sync(false)
    }

    fn queue_button(&mut self, code: u32, pressed: bool) {
        let ms = self.now_ms();
        let state =
            if pressed { wl_pointer::ButtonState::Pressed } else { wl_pointer::ButtonState::Released };
        let active = self.active.as_mut().expect("checked active");
        active.pointer.button(ms, code, state);
        active.pointer.frame();
    }

    fn release_button_or_retire(&mut self, code: u32) -> Result<()> {
        if self.active.is_none() {
            bail!("virtual pointer disconnected after unconfirmed button release");
        }
        self.queue_button(code, false);
        let rel = self.sync(true);
        if rel.is_err() {
            self.retire();
        }
        rel
    }

    fn do_click(&mut self, x: i32, y: i32, button: &str, count: u32) -> Result<()> {
        self.ensure_active()?;
        self.stop.check_live()?;
        let code = parse_button(button)?;
        ensure!((1..=3).contains(&count), "expected left|middle|right and 1..3 clicks");
        self.do_move(x, y)?;
        for _ in 0..count {
            self.ensure_active()?;
            self.stop.check_live()?;
            // Once press + frame is queued on the Wayland socket, always execute bounded release
            // with a fresh sync token even if the press sync timed out or was cancelled.
            self.queue_button(code, true);
            let press_res = self.sync(false);
            let release_res = self.release_button_or_retire(code);
            press_res.and(release_res)?;
        }
        Ok(())
    }

    fn do_drag(&mut self, x: i32, y: i32, end_x: i32, end_y: i32, button: &str) -> Result<()> {
        self.ensure_active()?;
        self.stop.check_live()?;
        let code = parse_button(button)?;
        self.check_point(end_x, end_y)?;
        self.do_move(x, y)?;
        self.ensure_active()?;
        self.stop.check_live()?;
        self.queue_button(code, true);
        let press_res = self.sync(false);
        let drag_res = match press_res {
            Ok(()) => (|| -> Result<()> {
                for i in 1..=16 {
                    self.stop.wait_interruptible(Duration::from_millis(8))?;
                    let mx = x + (end_x - x) * i / 16;
                    let my = y + (end_y - y) * i / 16;
                    self.do_move(mx, my)?;
                }
                Ok(())
            })(),
            Err(e) => Err(e),
        };
        let release_res = self.release_button_or_retire(code);
        drag_res.and(release_res)
    }

    fn do_scroll(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> Result<()> {
        self.ensure_active()?;
        self.stop.check_live()?;
        ensure!((-100..=100).contains(&dx) && (-100..=100).contains(&dy), "scroll exceeds 100 detents");
        self.do_move(x, y)?;
        for (axis, steps) in
            [(wl_pointer::Axis::VerticalScroll, dy), (wl_pointer::Axis::HorizontalScroll, dx)]
        {
            if steps != 0 {
                self.stop.check_live()?;
                let ms = self.now_ms();
                let active = self.active.as_mut().expect("checked active");
                // wayland-client converts `f64` to wl_fixed_t internally (scaling by 256).
                active.pointer.axis_discrete(ms, axis, 15.0 * (steps as f64), steps);
                active.pointer.frame();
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
        Self::connect_with_timeouts(
            wayland_display,
            width,
            height,
            Duration::from_secs(2),
            Duration::from_millis(350),
            stop,
        )
    }

    pub(crate) fn connect_with_timeouts(
        wayland_display: PathBuf,
        width: u32,
        height: u32,
        normal_timeout: Duration,
        release_timeout: Duration,
        stop: StopControl,
    ) -> Result<Self> {
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<()>>(1);
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<(PointerCmd, mpsc::SyncSender<Result<()>>)>(4);
        let handle = thread::Builder::new()
            .name("kmscua-pointer".into())
            .spawn(move || {
                let mut worker = match Worker::connect(
                    wayland_display,
                    width,
                    height,
                    normal_timeout,
                    release_timeout,
                    stop,
                ) {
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
                            worker.retire();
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
