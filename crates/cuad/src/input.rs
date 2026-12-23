//! Virtual input through uinput: an absolute pointer, keyboard and pen.
//! The pointer and pen are rebuilt when the desktop rect changes.
//!
//! The pointer's `ABS_X`/`ABS_Y` range equals the desktop rect, so
//! `ABS(x, y)` lands at desktop pixel `(x, y)`: the same space the screenshot
//! is in. Compositors map an absolute device linearly across the whole
//! logical desktop, which is why desktop space has to be a uniform scaling of
//! the compositor's layout (see `capture.rs`) and why the range must track it.
//!
//! Composite gestures release their own presses on error or client disconnect.
//! Explicit key/button down requests can span calls. Other physical and
//! virtual devices can send events at any time.

use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use evdev::{
    uinput::VirtualDevice, AbsInfo, AbsoluteAxisCode, AttributeSet, EventType, InputEvent,
    KeyCode, PropType, RelativeAxisCode, UinputAbsSetup,
};
use kmscua_proto::{Button, Rect};
use rustix::event::{poll, PollFd, PollFlags, Timespec};

use crate::keymap;

mod pen;
use pen::build_pen;

pub const POINTER_NAME: &str = "kmscua absolute pointer";
pub const KEYBOARD_NAME: &str = "kmscua keyboard";
pub const PEN_NAME: &str = "kmscua pen";

/// Device names carry the seat so a udev rule can route them:
/// `kmscua@<seat> absolute pointer`, `kmscua@<seat> keyboard`,
/// `kmscua@<seat> pen`.
pub fn device_names(seat: Option<&str>) -> (String, String, String) {
    match seat {
        Some(s) => (
            format!("kmscua@{s} absolute pointer"),
            format!("kmscua@{s} keyboard"),
            format!("kmscua@{s} pen"),
        ),
        None => (
            POINTER_NAME.to_string(),
            KEYBOARD_NAME.to_string(),
            PEN_NAME.to_string(),
        ),
    }
}

const KEY_MAX_CODE: u16 = 0x2ff;
/// KEY_MICMUTE, the last plain keyboard code before the BTN_* ranges.
const KEYBOARD_MAX_CODE: u16 = 248;

/// One successful absolute motion. Keep only the latest, so a drag cannot
/// leave a queue of old positions for the capture thread to measure against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Motion {
    pub position: (i32, i32),
    pub at: Instant,
}

#[derive(Default)]
struct MotionState {
    /// The ABS range expected by capture, or None without a reliable mapping.
    desktop: Option<Rect>,
    last: Option<Motion>,
}

#[derive(Clone, Default)]
pub struct MotionTracker(Arc<Mutex<MotionState>>);

impl MotionTracker {
    /// Serialize emission with layout invalidation. A failed or still
    /// incorrectly ranged pointer must never provide a calibration sample.
    fn emit(&self, desktop: Rect, position: (i32, i32), send: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        state.last = None;
        send()?;
        if state.desktop == Some(desktop) {
            state.last = Some(Motion { position, at: Instant::now() });
        }
        Ok(())
    }

    pub fn reset(&self, desktop: Option<Rect>) {
        *self.0.lock().unwrap() = MotionState { desktop, last: None };
    }

    pub fn latest(&self) -> Option<Motion> {
        self.0.lock().unwrap().last
    }

    /// An injection may have arrived while the capture thread read the plane.
    pub fn consume(&self, motion: Motion) -> bool {
        let mut state = self.0.lock().unwrap();
        if state.last != Some(motion) {
            return false;
        }
        state.last = None;
        true
    }
}

/// An empty interest mask still wakes on POLLHUP, POLLERR or POLLNVAL.
/// Don't request POLLRDHUP: a caller may close its write half while
/// continuing to wait for the response.
fn wait(socket: Option<&UnixStream>, duration: Duration) -> Result<()> {
    let Some(socket) = socket else {
        if !duration.is_zero() {
            sleep(duration);
        }
        return Ok(());
    };
    let mut peer = [PollFd::new(socket, PollFlags::empty())];
    let deadline = Instant::now() + duration;
    loop {
        let timeout = Timespec::try_from(deadline.saturating_duration_since(Instant::now()))?;
        match poll(&mut peer, Some(&timeout)) {
            Ok(0) => return Ok(()),
            Ok(_) => bail!("input cancelled: client disconnected"),
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(e).context("monitor input client"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    Key(u16),
    Button(Button),
}

pub(crate) trait Device {
    fn emit(&mut self, events: &[InputEvent]) -> std::io::Result<()>;
}

impl Device for VirtualDevice {
    fn emit(&mut self, events: &[InputEvent]) -> std::io::Result<()> {
        VirtualDevice::emit(self, events)
    }
}

pub struct Input<D = VirtualDevice> {
    pointer: D,
    keyboard: D,
    pen: Option<D>,
    names: (String, String, String),
    desktop: Rect,
    motion: MotionTracker,
    client: Option<UnixStream>,
    held: Vec<Control>,
    /// Pause between press and release, and between clicks.
    tap_ms: u64,
}

impl Input {
    /// The uinput device names, as udev and the compositor see them.
    pub fn names(&self) -> (String, String, String) {
        let (pointer, keyboard, mut pen) = self.names.clone();
        if self.pen.is_none() {
            pen.clear();
        }
        (pointer, keyboard, pen)
    }

    pub fn create(desktop: Rect, seat: Option<&str>) -> Result<Self> {
        let (pointer_name, keyboard_name, pen_name) = device_names(seat);
        let pointer = build_pointer(&pointer_name, desktop)?;
        let pen = build_pen(&pen_name, desktop);

        // KEY_ESC..=KEY_MICMUTE: every keyboard key including media keys, and
        // nothing from the BTN_* ranges. Advertising joystick buttons makes
        // udev tag the device ID_INPUT_JOYSTICK and libinput then ignores it
        // as a keyboard (measured: Escape never arrived).
        let mut keys: AttributeSet<KeyCode> = AttributeSet::new();
        for code in 1..=KEYBOARD_MAX_CODE {
            keys.insert(KeyCode(code));
        }
        let keyboard = VirtualDevice::builder()
            .context("uinput builder")?
            .name(&keyboard_name)
            .with_keys(&keys)?
            .build()
            .context("create uinput keyboard")?;

        // udev and libinput need a moment to bind the new devices; RustDesk
        // measured ~400 ms. We pay it once, at start, never per request.
        sleep(Duration::from_millis(600));

        Ok(Self {
            pointer,
            keyboard,
            pen,
            names: (pointer_name, keyboard_name, pen_name),
            desktop,
            motion: MotionTracker::default(),
            client: None,
            held: Vec::new(),
            tap_ms: 30,
        })
    }

    pub fn desktop(&self) -> Rect {
        self.desktop
    }

    pub fn motion(&self) -> MotionTracker {
        self.motion.clone()
    }

    /// Rebuild the pointer and pen for a new desktop rect. The ABS range is fixed at
    /// device creation, so this is a new uinput device; the compositor binds
    /// it like a freshly plugged mouse (the same ~600 ms as at start). The
    /// keyboard is untouched. No-op when the rect is unchanged.
    pub fn set_desktop(&mut self, desktop: Rect) -> Result<()> {
        if desktop == self.desktop {
            return Ok(());
        }
        for b in [Button::Left, Button::Right, Button::Middle] {
            let _ = self.button(b, false);
        }
        let pointer = build_pointer(&self.names.0, desktop)?;
        let pen = build_pen(&self.names.2, desktop);
        self.pointer = pointer;
        self.pen = pen;
        self.held.retain(|c| matches!(c, Control::Key(_)));
        self.desktop = desktop;
        sleep(Duration::from_millis(600));
        log::info!(
            "pointer/pen range now {}x{} at ({},{})",
            desktop.width,
            desktop.height,
            desktop.x,
            desktop.y
        );
        Ok(())
    }
}

impl<D: Device> Input<D> {
    pub fn has_held_controls(&self) -> bool {
        !self.held.is_empty()
    }

    /// The requesting connection, for this request only. Poll it directly
    /// during pauses so even a long hold is interrupted without a timer loop.
    pub fn watch(&mut self, socket: Option<UnixStream>) {
        self.client = socket;
    }

    fn pause(&self, duration: Duration) -> Result<()> {
        wait(self.client.as_ref(), duration)
    }

    fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        let d = self.desktop;
        (
            x.clamp(d.x, d.x + d.width as i32 - 1),
            y.clamp(d.y, d.y + d.height as i32 - 1),
        )
    }

    pub fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        self.pause(Duration::ZERO)?;
        let (x, y) = self.clamp(x, y);
        self.motion.emit(self.desktop, (x, y), || {
            self.pointer
                .emit(&[
                    InputEvent::new_now(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, x),
                    InputEvent::new_now(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, y),
                ])
                .context("emit pointer motion")
        })
    }

    pub fn button(&mut self, button: Button, down: bool) -> Result<()> {
        self.set(Control::Button(button), down)
    }

    pub fn key(&mut self, code: u16, down: bool) -> Result<()> {
        if code == 0 || code > KEY_MAX_CODE {
            bail!("keycode {code} out of range");
        }
        self.set(Control::Key(code), down)
    }

    fn set(&mut self, control: Control, down: bool) -> Result<()> {
        if down {
            self.pause(Duration::ZERO)?;
            if self.held.contains(&control) {
                return Ok(());
            }
            // emit writes the event and SYN separately. Track a possible
            // press before either write and forget it only on a successful up.
            self.held.push(control);
        }
        let (device, code) = match control {
            Control::Key(code) => (&mut self.keyboard, code),
            Control::Button(b) => (&mut self.pointer, button_code(b)),
        };
        let event = InputEvent::new_now(EventType::KEY.0, code, down as i32);
        if let Err(e) = device.emit(&[event]) {
            if down {
                self.set(control, false)?;
                return Err(e).context("emit key or button press");
            }
            // Up is idempotent, including if only the final SYN failed.
            device.emit(&[event]).context("retry key or button release")?;
        }
        if !down {
            self.held.retain(|c| *c != control);
        }
        Ok(())
    }

    /// Nested scopes (e.g. a modified drag) release only the controls
    /// they acquired. Never check cancellation before sending releases.
    fn with_pressed<T>(
        &mut self,
        controls: impl IntoIterator<Item = Control>,
        spacing: Duration,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let before = self.held.len();
        let result = (|| {
            for control in controls {
                self.set(control, true)?;
                if !spacing.is_zero() {
                    self.pause(spacing)?;
                }
            }
            f(self)
        })();
        self.release_since(before, spacing)?;
        result
    }

    fn release_since(&mut self, before: usize, spacing: Duration) -> Result<()> {
        let mut result = Ok(());
        for index in (before..self.held.len()).rev() {
            if let Err(e) = self.set(self.held[index], false) {
                result = Err(e.context("release key or button"));
            }
            if !spacing.is_zero() && result.is_ok() {
                result = self.pause(spacing);
            }
        }
        result
    }

    pub fn with_modifiers<T>(
        &mut self,
        names: &[String],
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        if names.is_empty() {
            return f(self);
        }
        let codes = keymap::parse_combo(names)
            .ok_or_else(|| anyhow!("unknown modifier in {names:?}"))?;
        self.with_pressed(codes.into_iter().map(Control::Key), Duration::from_millis(12), f)
    }

    /// Hold a chord for `seconds`, then release. Bounded to 100 s.
    pub fn hold(&mut self, keys: &[String], seconds: f32) -> Result<()> {
        let secs = seconds.clamp(0.0, 100.0);
        self.with_modifiers(keys, |input| input.pause(Duration::from_secs_f32(secs)))
    }

    pub fn click(&mut self, x: i32, y: i32, button: Button, count: u32) -> Result<()> {
        self.move_to(x, y)?;
        let tap = Duration::from_millis(self.tap_ms);
        self.pause(tap)?;
        for i in 0..count.max(1) {
            if i > 0 {
                self.pause(Duration::from_millis(60))?;
            }
            self.with_pressed([Control::Button(button)], Duration::ZERO, |input| input.pause(tap))?;
        }
        Ok(())
    }

    pub fn drag(
        &mut self,
        from: (i32, i32),
        to: (i32, i32),
        button: Button,
        steps: u32,
    ) -> Result<()> {
        self.move_to(from.0, from.1)?;
        self.pause(Duration::from_millis(self.tap_ms))?;
        self.with_pressed([Control::Button(button)], Duration::ZERO, |input| {
            input.pause(Duration::from_millis(60))?;
            let steps = i64::from(steps.clamp(1, 200));
            for i in 1..=steps {
                let lerp = |a: i32, b: i32| {
                    (i64::from(a) + (i64::from(b) - i64::from(a)) * i / steps) as i32
                };
                input.move_to(lerp(from.0, to.0), lerp(from.1, to.1))?;
                input.pause(Duration::from_millis(8))?;
            }
            input.pause(Duration::from_millis(60))
        })
    }

    /// Wheel detents; `dy > 0` scrolls down (content moves up).
    pub fn scroll(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> Result<()> {
        self.move_to(x, y)?;
        self.pause(Duration::from_millis(self.tap_ms))?;
        let (sx, sy) = (dx.signum(), dy.signum());
        for _ in 0..dx.unsigned_abs().min(50) {
            self.pointer
                .emit(&[InputEvent::new_now(
                    EventType::RELATIVE.0,
                    RelativeAxisCode::REL_HWHEEL.0,
                    sx,
                )])
                .context("emit hwheel")?;
            self.pause(Duration::from_millis(15))?;
        }
        for _ in 0..dy.unsigned_abs().min(50) {
            // REL_WHEEL positive is "up" in evdev.
            self.pointer
                .emit(&[InputEvent::new_now(
                    EventType::RELATIVE.0,
                    RelativeAxisCode::REL_WHEEL.0,
                    -sy,
                )])
                .context("emit wheel")?;
            self.pause(Duration::from_millis(15))?;
        }
        Ok(())
    }

    /// Press the chord in order, release in reverse. Always releases.
    pub fn combo(&mut self, keys: &[String]) -> Result<()> {
        if keys.is_empty() {
            bail!("empty key combo");
        }
        self.with_modifiers(keys, |input| input.pause(Duration::from_millis(input.tap_ms)))
    }

    /// ASCII only. Returns the index of the first character it could not type.
    pub fn type_text(&mut self, text: &str, delay_ms: u32) -> Result<()> {
        let delay = Duration::from_millis(delay_ms.max(4) as u64);
        for (i, ch) in text.chars().enumerate() {
            let (code, shift) = keymap::char_to_key(ch)
                .ok_or_else(|| anyhow!("cannot type {ch:?} at index {i}: not on the US keymap; paste it via the clipboard"))?;
            let modifiers = shift.then_some(Control::Key(KeyCode::KEY_LEFTSHIFT.0));
            let keys = modifiers.into_iter().chain([Control::Key(code)]);
            self.with_pressed(keys, Duration::ZERO, |input| input.pause(delay))?;
            self.pause(delay)?;
        }
        Ok(())
    }

    /// One-pixel nudge and back, to wake a blanked output. Harmless otherwise.
    pub fn wake(&mut self) -> Result<()> {
        self.pause(Duration::ZERO)?;
        self.pointer
            .emit(&[InputEvent::new_now(
                EventType::RELATIVE.0,
                RelativeAxisCode::REL_WHEEL.0,
                0,
            )])
            .ok();
        let d = self.desktop;
        let cx = d.x + d.width as i32 / 2;
        let cy = d.y + d.height as i32 / 2;
        self.move_to(cx + 1, cy)?;
        self.pause(Duration::from_millis(20))?;
        self.move_to(cx, cy)
    }

    /// Release all controls owned by this virtual device on shutdown.
    pub fn release_all(&mut self) {
        if let Err(e) = self.release_since(0, Duration::ZERO) {
            log::warn!("shutdown: {e:#}");
        }
    }
}

fn build_pointer(name: &str, desktop: Rect) -> Result<VirtualDevice> {
    let w = desktop.width.max(1) as i32;
    let h = desktop.height.max(1) as i32;
    let abs_x = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_X,
        AbsInfo::new(0, desktop.x, desktop.x + w - 1, 0, 0, 0),
    );
    let abs_y = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_Y,
        AbsInfo::new(0, desktop.y, desktop.y + h - 1, 0, 0, 0),
    );
    let buttons = AttributeSet::from_iter([
        KeyCode::BTN_LEFT,
        KeyCode::BTN_RIGHT,
        KeyCode::BTN_MIDDLE,
        KeyCode::BTN_SIDE,
        KeyCode::BTN_EXTRA,
    ]);
    let wheels =
        AttributeSet::from_iter([RelativeAxisCode::REL_WHEEL, RelativeAxisCode::REL_HWHEEL]);
    let props = AttributeSet::from_iter([PropType::DIRECT]);
    VirtualDevice::builder()
        .context("uinput builder (is /dev/uinput present and writable?)")?
        .name(name)
        .with_properties(&props)?
        .with_absolute_axis(&abs_x)?
        .with_absolute_axis(&abs_y)?
        .with_relative_axes(&wheels)?
        .with_keys(&buttons)?
        .build()
        .context("create uinput absolute pointer")
}

fn button_code(b: Button) -> u16 {
    match b {
        Button::Left => KeyCode::BTN_LEFT.0,
        Button::Right => KeyCode::BTN_RIGHT.0,
        Button::Middle => KeyCode::BTN_MIDDLE.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kmscua_proto::PenPoint;

    #[derive(Default)]
    struct Recorder {
        keys: Vec<(u16, i32)>,
        all: Vec<(u16, u16, i32)>,
        disconnect: Option<(u16, UnixStream)>,
        fail_once: Option<(u16, i32)>,
        fail_always: Option<(u16, i32)>,
    }

    impl Device for Recorder {
        fn emit(&mut self, events: &[InputEvent]) -> std::io::Result<()> {
            for event in events {
                self.all.push((event.event_type().0, event.code(), event.value()));
            }
            for event in events.iter().filter(|e| e.event_type() == EventType::KEY) {
                self.keys.push((event.code(), event.value()));
                if event.value() == 1
                    && self.disconnect.as_ref().is_some_and(|(key, _)| *key == event.code())
                {
                    self.disconnect = None;
                }
                if self.fail_once == Some((event.code(), event.value()))
                    || self.fail_always == Some((event.code(), event.value()))
                {
                    self.fail_once = None;
                    return Err(std::io::Error::other("failed SYN"));
                }
            }
            Ok(())
        }
    }

    fn recording_input() -> Input<Recorder> {
        Input {
            pointer: Recorder::default(),
            keyboard: Recorder::default(),
            pen: Some(Recorder::default()),
            names: device_names(None),
            desktop: Rect { x: 0, y: 0, width: 100, height: 100 },
            motion: MotionTracker::default(),
            client: None,
            held: Vec::new(),
            tap_ms: 0,
        }
    }

    #[test]
    fn client_can_half_close_and_disconnect_wakes_a_long_pause() {
        let (client, server) = UnixStream::pair().unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        wait(Some(&server), Duration::from_millis(5)).unwrap();
        let close = std::thread::spawn(move || {
            sleep(Duration::from_millis(50));
            drop(client);
        });
        let start = Instant::now();
        let err = wait(Some(&server), Duration::from_secs(4)).unwrap_err();
        assert!(err.to_string().contains("client disconnected"));
        assert!(start.elapsed() < Duration::from_secs(2));
        close.join().unwrap();
    }

    #[test]
    fn cancelled_hold_retries_failed_release() {
        let (client, server) = UnixStream::pair().unwrap();
        let mut input = recording_input();
        input.watch(Some(server));
        let ctrl = KeyCode::KEY_LEFTCTRL.0;
        input.keyboard.disconnect = Some((ctrl, client));
        input.keyboard.fail_once = Some((ctrl, 0));
        assert!(input.hold(&["ctrl".into()], 4.0).is_err());
        assert_eq!(input.keyboard.keys, [(ctrl, 1), (ctrl, 0), (ctrl, 0)]);
        assert!(input.held.is_empty());
    }

    #[test]
    fn disconnect_during_drag_unwinds_only_this_gestures_controls() {
        let (client, server) = UnixStream::pair().unwrap();
        let mut input = recording_input();
        let alt = KeyCode::KEY_LEFTALT.0;
        let ctrl = KeyCode::KEY_LEFTCTRL.0;
        let left = KeyCode::BTN_LEFT.0;
        let right = KeyCode::BTN_RIGHT.0;
        input.key(alt, true).unwrap();
        input.button(Button::Right, true).unwrap();
        input.watch(Some(server));
        input.pointer.disconnect = Some((left, client));
        let result = input.with_modifiers(&["alt".into(), "ctrl".into()], |i| {
            i.drag((1, 2), (20, 30), Button::Left, 10)
        });
        assert!(result.is_err());
        assert_eq!(input.pointer.keys, [(right, 1), (left, 1), (left, 0)]);
        assert_eq!(input.keyboard.keys, [(alt, 1), (ctrl, 1), (ctrl, 0)]);
        assert_eq!(input.held, [Control::Key(alt), Control::Button(Button::Right)]);
    }

    #[test]
    fn interrupted_typing_releases_shift_and_key_even_on_partial_write() {
        let shift = KeyCode::KEY_LEFTSHIFT.0;
        let a = KeyCode::KEY_A.0;
        for disconnect in [false, true] {
            let mut input = recording_input();
            if disconnect {
                let (client, server) = UnixStream::pair().unwrap();
                input.watch(Some(server));
                input.keyboard.disconnect = Some((a, client));
            } else {
                input.keyboard.fail_once = Some((a, 1));
            }
            assert!(input.type_text("Ab", 4).is_err());
            assert_eq!(input.keyboard.keys, [(shift, 1), (a, 1), (a, 0), (shift, 0)]);
            assert!(input.held.is_empty());
            input.watch(None);
            input.type_text("b", 4).unwrap();
        }
    }

    #[test]
    fn invalid_stroke_never_presses_a_modifier_or_touches_the_tablet() {
        let mut input = recording_input();
        let p = PenPoint { x: 10, y: 20, pressure: 0.5, tilt_x: 0, tilt_y: 0 };
        let mut reject = |points: &[PenPoint], duration| {
            assert!(input.pen_gesture(points, false, true, duration, &["ctrl".into()]).is_err());
            assert!(input.keyboard.all.is_empty());
            assert!(input.pen.as_ref().unwrap().all.is_empty());
        };
        reject(&[], None);
        reject(&vec![p; kmscua_proto::MAX_PEN_POINTS + 1], None);
        reject(&[p], Some(0.1));
        for duration in [0.0, 10.01, f32::NAN] {
            reject(&[p, p], Some(duration));
        }
        for bad in [
            PenPoint { x: -1, ..p },
            PenPoint { y: 100, ..p },
            PenPoint { pressure: f32::NAN, ..p },
            PenPoint { pressure: 1.01, ..p },
            PenPoint { tilt_x: -65, ..p },
            PenPoint { tilt_y: 64, ..p },
        ] {
            reject(&[p, bad], None);
        }
        let mods = ["ctrl".into(), "typo".into()];
        assert!(input.pen_gesture(&[p], false, false, None, &mods).is_err());
        assert!(input.keyboard.all.is_empty());
        assert!(input.pen.as_ref().unwrap().all.is_empty());
    }

    #[test]
    fn pen_approaches_both_desktop_edges_before_contact() {
        for (x, expected) in [(-20, [-14, -16, -18, -20]), (79, [73, 75, 77, 79])] {
            let mut input = recording_input();
            input.desktop.x = -20;
            let p = PenPoint { x, y: 20, pressure: 0.5, tilt_x: 0, tilt_y: 0 };
            input.pen_gesture(&[p], false, false, None, &[]).unwrap();
            let events = &input.pen.as_ref().unwrap().all;
            let down = (EventType::KEY.0, KeyCode::BTN_TOUCH.0, 1);
            let contact = events.iter().position(|e| *e == down).unwrap();
            let hover = |axis: AbsoluteAxisCode| {
                events[..contact].iter()
                    .filter(|(t, c, _)| *t == EventType::ABSOLUTE.0 && *c == axis.0)
                    .map(|(_, _, v)| *v)
                    .collect::<Vec<_>>()
            };
            assert_eq!(hover(AbsoluteAxisCode::ABS_X), expected);
            assert_eq!(hover(AbsoluteAxisCode::ABS_DISTANCE), [10, 7, 5, 3]);
            assert_eq!(hover(AbsoluteAxisCode::ABS_PRESSURE), [0]);
        }
    }

    #[test]
    fn cancelled_hover_discards_mouse_sample_without_pressing_modifiers() {
        let (client, server) = UnixStream::pair().unwrap();
        let mut input = recording_input();
        input.motion.reset(Some(input.desktop));
        input.move_to(7, 8).unwrap();
        let stale = input.motion.latest().unwrap();
        let tool = KeyCode::BTN_TOOL_PEN.0;
        input.pen.as_mut().unwrap().disconnect = Some((tool, client));
        input.watch(Some(server));
        let p = PenPoint { x: 10, y: 20, pressure: 0.5, tilt_x: 0, tilt_y: 0 };
        let err = input.pen_gesture(&[p], false, false, None, &["ctrl".into()]).unwrap_err();
        assert!(err.to_string().contains("client disconnected"));
        assert!(input.keyboard.keys.is_empty());
        assert_eq!(input.pen.as_ref().unwrap().keys, [(tool, 1), (tool, 0)]);
        assert_eq!(input.motion.latest(), None);
        assert!(!input.motion.consume(stale));
    }

    #[test]
    fn partial_pen_or_modifier_press_unwinds_only_started_controls() {
        let tool = KeyCode::BTN_TOOL_PEN.0;
        let shift = KeyCode::KEY_LEFTSHIFT.0;
        let touch = KeyCode::BTN_TOUCH.0;
        let p = PenPoint { x: 10, y: 20, pressure: 0.5, tilt_x: 0, tilt_y: 0 };
        for code in [tool, shift, touch] {
            let mut input = recording_input();
            if code == shift {
                input.keyboard.fail_once = Some((code, 1));
            } else {
                input.pen.as_mut().unwrap().fail_once = Some((code, 1));
            }
            assert!(input.pen_gesture(&[p], false, false, None, &["shift".into()]).is_err());
            let pen = input.pen.as_ref().unwrap();
            if code == tool {
                assert!(input.keyboard.keys.is_empty());
            } else {
                assert!(pen.all.contains(&(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, p.x)));
                assert_eq!(input.keyboard.keys, [(shift, 1), (shift, 0)]);
            }
            if code == touch {
                assert_eq!(pen.keys, [(tool, 1), (touch, 1), (touch, 0), (tool, 0)]);
            } else {
                assert_eq!(pen.keys, [(tool, 1), (tool, 0)]);
            }
            assert!(!input.has_held_controls());
        }
    }

    #[test]
    fn disconnect_retries_eraser_lift_before_leaving_proximity() {
        let (client, server) = UnixStream::pair().unwrap();
        let mut input = recording_input();
        let touch = KeyCode::BTN_TOUCH.0;
        let rubber = KeyCode::BTN_TOOL_RUBBER.0;
        let shift = KeyCode::KEY_LEFTSHIFT.0;
        let pen = input.pen.as_mut().unwrap();
        pen.disconnect = Some((touch, client));
        pen.fail_once = Some((touch, 0));
        input.watch(Some(server));
        let p = PenPoint { x: 10, y: 20, pressure: 1.0, tilt_x: 0, tilt_y: 0 };
        let err = input.pen_gesture(&[p, PenPoint { x: 90, ..p }], true, true, None, &["shift".into()])
            .unwrap_err();
        assert!(err.to_string().contains("client disconnected"));
        let pen = input.pen.as_ref().unwrap();
        assert_eq!(pen.keys, [(rubber, 1), (touch, 1), (touch, 0), (touch, 0), (rubber, 0)]);
        assert!(!pen.all.contains(&(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, 90)));
        assert_eq!(input.keyboard.keys, [(shift, 1), (shift, 0)]);
        assert!(!input.has_held_controls());
    }

    #[test]
    fn unrecoverable_pen_release_drops_device_and_unwinds_modifiers() {
        let p = PenPoint { x: 10, y: 20, pressure: 0.5, tilt_x: 0, tilt_y: 0 };
        for code in [KeyCode::BTN_TOUCH, KeyCode::BTN_TOOL_PEN] {
            let mut input = recording_input();
            input.pen.as_mut().unwrap().fail_always = Some((code.0, 0));
            let mods = ["ctrl".into()];
            assert!(input.pen_gesture(&[p], false, false, None, &mods).is_err());
            assert!(input.pen.is_none());
            assert!(!input.has_held_controls());
            assert!(input.pen_gesture(&[p], false, false, None, &mods).is_err());
            let ctrl = KeyCode::KEY_LEFTCTRL.0;
            assert_eq!(input.keyboard.keys, [(ctrl, 1), (ctrl, 0)]);
            assert!(input.pointer.all.is_empty());
        }
    }

    #[test]
    fn pen_stroke_emits_pressure_tilt_and_releases() {
        let mut input = recording_input();
        let points = [
            kmscua_proto::PenPoint { x: 10, y: 20, pressure: 0.0, tilt_x: -64, tilt_y: 63 },
            kmscua_proto::PenPoint { x: 50, y: 20, pressure: 1.0, tilt_x: 63, tilt_y: -64 },
        ];
        input.pen_gesture(&points, false, false, Some(0.08), &[]).unwrap();
        let pen = input.pen.as_ref().unwrap();
        assert!(pen.keys.contains(&(KeyCode::BTN_TOOL_PEN.0, 1)));
        assert!(pen.keys.contains(&(KeyCode::BTN_TOUCH.0, 1)));
        assert!(pen.keys.contains(&(KeyCode::BTN_TOUCH.0, 0)));
        assert!(pen.keys.contains(&(KeyCode::BTN_TOOL_PEN.0, 0)));
        let pressures: Vec<i32> = pen
            .all
            .iter()
            .filter(|(t, c, _)| *t == EventType::ABSOLUTE.0 && *c == AbsoluteAxisCode::ABS_PRESSURE.0)
            .map(|(_, _, v)| *v)
            .collect();
        assert!(pressures.contains(&0));
        assert!(pressures.contains(&4095));
        assert!(pen.all.iter().any(|(t, c, v)| *t == EventType::ABSOLUTE.0
            && *c == AbsoluteAxisCode::ABS_TILT_X.0
            && *v == -64));
        assert!(pen.all.iter().any(|(t, c, v)| *t == EventType::ABSOLUTE.0
            && *c == AbsoluteAxisCode::ABS_TILT_Y.0
            && *v == 63));
    }

    #[test]
    fn sample_is_bound_to_the_last_successful_motion_and_layout() {
        let tracker = MotionTracker::default();
        let d = Rect { x: 0, y: 0, width: 100, height: 200 };
        let moved = Rect { x: -20, ..d };
        tracker.reset(Some(d));
        tracker.emit(d, (5, 10), || Ok(())).unwrap();
        let first = tracker.latest().unwrap();
        tracker.emit(d, (12, 30), || Ok(())).unwrap();
        assert!(!tracker.consume(first));
        assert_eq!(tracker.latest().unwrap().position, (12, 30));
        tracker.reset(Some(moved));
        assert_eq!(tracker.latest(), None);
        tracker.emit(d, (12, 30), || Ok(())).unwrap();
        assert_eq!(tracker.latest(), None);
        tracker.emit(moved, (19, 30), || Ok(())).unwrap();
        assert!(tracker.consume(tracker.latest().unwrap()));
        assert_eq!(tracker.latest(), None);
        tracker.emit(moved, (19, 30), || Ok(())).unwrap();
        assert!(tracker.emit(moved, (19, 35), || bail!("simulated emit failure")).is_err());
        assert_eq!(tracker.latest(), None);
    }
}
