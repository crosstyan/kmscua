use std::{collections::HashMap, ffi::CString, thread::sleep, time::Duration};

use super::*;
use kmscua::Button;
use x11rb::protocol::xtest::ConnectionExt as _;
use xkeysym::{key, Keysym};

#[derive(Clone, Copy, PartialEq)]
enum Control {
    Key(u8),
    Button(u8),
}

#[derive(Default)]
pub(super) struct Controls {
    down: Vec<Control>,
    borrowed: Vec<u8>,
}

impl Controls {
    pub(super) fn is_idle(&self) -> bool {
        self.down.is_empty()
    }

    pub(super) fn has_held_keys(&self) -> bool {
        self.down.iter().any(|c| matches!(c, Control::Key(_)))
    }

    pub(super) fn needs_release(&self) -> bool {
        self.needs_release_from(0)
    }

    pub(super) fn needs_release_from(&self, start: usize) -> bool {
        self.down.len() > start || !self.borrowed.is_empty()
    }
}

fn button(b: Button) -> Control {
    Control::Button(match b {
        Button::Left => 1,
        Button::Middle => 2,
        Button::Right => 3,
    })
}

fn named(name: &str) -> Result<u32> {
    let lower = name.trim().to_lowercase();
    let sym = match lower.as_str() {
        "ctrl" | "control" | "lctrl" => key::Control_L,
        "shift" | "lshift" => key::Shift_L,
        "alt" | "meta" | "lalt" => key::Alt_L,
        "super" | "win" | "cmd" | "command" => key::Super_L,
        "enter" => key::Return,
        "esc" => key::Escape,
        "del" => key::Delete,
        "pageup" => key::Page_Up,
        "pagedown" => key::Page_Down,
        "plus" => key::equal,
        _ if lower.chars().count() == 1 => Keysym::from_char(lower.chars().next().unwrap()).raw(),
        _ => {
            use xkbcommon_dl::{xkb_keysym_flags::XKB_KEYSYM_CASE_INSENSITIVE, xkbcommon_option};
            let lib = xkbcommon_option().context("key names require libxkbcommon")?;
            let name = CString::new(lower)?;
            unsafe { (lib.xkb_keysym_from_name)(name.as_ptr(), XKB_KEYSYM_CASE_INSENSITIVE) }
        }
    };
    ensure!(sym != 0, "unknown key {name:?}");
    Ok(sym)
}

struct Keymap {
    codes: HashMap<u32, (u8, bool)>,
    spare: Vec<u8>,
}

impl Session {
    fn keymap(&self) -> Result<Keymap> {
        let setup = self.conn.setup();
        let first = setup.min_keycode;
        let count = setup.max_keycode - first + 1;
        let reply = self.conn.get_keyboard_mapping(first, count)?.reply()?;
        let width = usize::from(reply.keysyms_per_keycode);
        ensure!(width > 0 && reply.keysyms.len() == count as usize * width, "invalid X keymap");
        let mut codes = HashMap::new();
        let mut spare = Vec::new();
        for (code, row) in (first..=setup.max_keycode).zip(reply.keysyms.chunks_exact(width)) {
            if row.iter().all(|&v| v == 0) {
                spare.push(code);
            } else if row[0] != 0 {
                codes.insert(row[0], (code, false));
                let upper = row.get(1).copied().unwrap_or(0);
                if upper != 0 {
                    codes.entry(upper).or_insert((code, true));
                } else if (key::a..=key::z).contains(&row[0]) {
                    codes.entry(row[0] - 32).or_insert((code, true));
                }
            }
        }
        Ok(Keymap { codes, spare })
    }

    fn remap(&mut self, map: &mut Keymap, sym: u32) -> Result<()> {
        let code = map.spare.pop().context("no spare X keycodes")?;
        self.conn.change_keyboard_mapping(1, code, 2, &[sym, sym])?.check()?;
        self.controls.borrowed.push(code);
        map.codes.insert(sym, (code, false));
        Ok(())
    }

    fn with_cleanup_budget<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let prev = *self.deadline.lock().unwrap();
        if let Some(dl) = prev {
            let floor = Instant::now() + super::TEARDOWN_TIMEOUT;
            if dl < floor {
                self.set_deadline_raw(Some(floor));
            }
        }
        let res = f(self);
        self.set_deadline_raw(prev);
        res
    }

    fn unbind(&mut self) -> Result<()> {
        if !self.controls.borrowed.is_empty() {
            self.with_cleanup_budget(|s| {
                sleep(Duration::from_millis(40));
                while let Some(&code) = s.controls.borrowed.last() {
                    s.conn.change_keyboard_mapping(1, code, 2, &[0, 0])?.check()?;
                    s.controls.borrowed.pop();
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn pause(&self, ms: u32) -> Result<()> {
        let end = Instant::now() + Duration::from_millis(ms.into());
        loop {
            ensure!(!self.cancelled.load(Ordering::Acquire), "X11 operation cancelled");
            ensure!(!self.interrupted.load(Ordering::Acquire), "X11 operation interrupted");
            if self.deadline.lock().unwrap().is_some_and(|dl| Instant::now() >= dl) {
                bail!("X11 request timed out");
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            sleep(left.min(Duration::from_millis(20)));
        }
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<()> {
        self.conn.xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, self.root, x, y, 0)?;
        self.conn.flush()?;
        Ok(())
    }

    fn set(&mut self, control: Control, down: bool) -> Result<()> {
        let pos = self.controls.down.iter().position(|&v| v == control);
        if pos.is_some() == down {
            return Ok(());
        }
        let (kind, code) = match control {
            Control::Key(code) => {
                (if down { xproto::KEY_PRESS_EVENT } else { xproto::KEY_RELEASE_EVENT }, code)
            }
            Control::Button(code) => {
                (if down { xproto::BUTTON_PRESS_EVENT } else { xproto::BUTTON_RELEASE_EVENT }, code)
            }
        };
        self.fake(kind, code, 0, 0)?;
        match pos {
            Some(i) => {
                self.controls.down.remove(i);
            }
            None => self.controls.down.push(control),
        }
        Ok(())
    }

    pub(super) fn release_from(&mut self, start: usize) -> Result<()> {
        while self.controls.down.len() > start {
            self.set(*self.controls.down.last().unwrap(), false)?;
        }
        self.unbind()?;
        self.conn.get_input_focus()?.reply()?;
        while self.conn.poll_for_event()?.is_some() {}
        Ok(())
    }

    fn move_to(&self, x: i32, y: i32) -> Result<()> {
        let r = self.desktop()?;
        ensure!(r.width != 0 && r.height != 0, "empty X screen");
        let x = x.clamp(0, r.width as i32 - 1);
        let y = y.clamp(0, r.height as i32 - 1);
        self.fake(xproto::MOTION_NOTIFY_EVENT, 0, x.try_into()?, y.try_into()?)
    }

    fn target(&self, x: i32, y: i32) -> Result<()> {
        self.move_to(x, y)?;
        self.pause(20)?;
        let root = self.conn.get_window_attributes(self.root)?.reply()?;
        if root.all_event_masks.contains(xproto::EventMask::SUBSTRUCTURE_REDIRECT) {
            return Ok(());
        }
        let child = self.conn.query_pointer(self.root)?.reply()?.child;
        if child != x11rb::NONE && !self.conn.get_window_attributes(child)?.reply()?.override_redirect {
            self.conn
                .set_input_focus(xproto::InputFocus::POINTER_ROOT, child, x11rb::CURRENT_TIME)?
                .check()?;
        }
        Ok(())
    }

    fn chord(&mut self, names: &[String]) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let mut map = self.keymap()?;
        for name in names {
            for part in (if name == "+" { "plus" } else { name }).split('+') {
                let sym = named(part)?;
                if !map.codes.contains_key(&sym) {
                    self.remap(&mut map, sym)?;
                    self.pause(20)?;
                }
                self.set(Control::Key(map.codes[&sym].0), true)?;
                self.pause(12)?;
            }
        }
        Ok(())
    }

    fn type_text(&mut self, text: &str, delay: u32) -> Result<()> {
        ensure!(
            !text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t')),
            "invalid control character"
        );
        let mut symbols = text
            .chars()
            .map(|c| match c {
                '\n' => key::Return,
                '\t' => key::Tab,
                _ => Keysym::from_char(c).raw(),
            })
            .peekable();
        let focus = || self.conn.get_input_focus()?.reply().map(|v| v.focus);
        let window = focus()?;
        self.pause(35)?;
        ensure!(focus()? == window, "focus changed before typing");
        while symbols.peek().is_some() {
            self.pause(0)?;
            let mut map = self.keymap()?;
            let mut chunk = Vec::new();
            while let Some(&sym) = symbols.peek() {
                if !map.codes.contains_key(&sym) {
                    if map.spare.is_empty() && !chunk.is_empty() {
                        break;
                    }
                    self.remap(&mut map, sym)?;
                }
                chunk.push(map.codes[&sym]);
                symbols.next();
            }
            if !self.controls.borrowed.is_empty() {
                self.pause(20)?;
            }
            for (code, shifted) in chunk {
                if shifted {
                    self.set(Control::Key(map.codes.get(&key::Shift_L).context("missing Shift")?.0), true)?;
                }
                self.set(Control::Key(code), true)?;
                self.pause(delay)?;
                self.set(Control::Key(code), false)?;
                if shifted {
                    self.set(Control::Key(map.codes[&key::Shift_L].0), false)?;
                }
                self.pause(delay)?;
            }
            self.unbind()?;
        }
        Ok(())
    }

    pub(super) fn input(&mut self, req: &Request) -> Result<()> {
        let before = self.controls.down.len();
        if let Request::KeyCombo { keys } | Request::KeyHold { keys, .. } = req {
            ensure!(!keys.is_empty(), "expected a key or chord");
        }
        let result = self.dispatch(req);
        let keep = if result.is_ok() && matches!(req, Request::PointerButton { .. }) {
            self.controls.down.len()
        } else {
            before
        };
        if self.controls.needs_release_from(keep) {
            if !self.poisoned.load(Ordering::Acquire) {
                // Give outstanding controls and borrowed keycodes a bounded cleanup budget even
                // after a successful dispatch with a tight deadline (preserving `shutdown_deadline`).
                self.with_cleanup_budget(|s| s.release_from(keep))?;
            }
            return result;
        }
        if result.is_ok() {
            if matches!(req, Request::PointerButton { .. }) {
                self.release_from(keep)?;
            } else {
                self.with_cleanup_budget(|s| s.release_from(keep))?;
            }
        }
        result
    }

    fn dispatch(&mut self, req: &Request) -> Result<()> {
        match req {
            Request::PointerMove { x, y } => self.move_to(*x, *y),
            Request::PointerButton { button: b, down } => self.set(button(*b), *down),
            Request::Click { x, y, button: b, count, modifiers } => {
                ensure!(!self.controls.down.contains(&button(*b)), "button is already held");
                self.chord(modifiers)?;
                self.target(*x, *y)?;
                for n in 0..*count {
                    if n > 0 {
                        self.pause(45)?;
                    }
                    self.set(button(*b), true)?;
                    self.pause(20)?;
                    self.set(button(*b), false)?;
                }
                Ok(())
            }
            Request::Drag { from_x, from_y, to_x, to_y, button: b, steps, modifiers } => {
                ensure!(!self.controls.down.contains(&button(*b)), "button is already held");
                self.chord(modifiers)?;
                self.target(*from_x, *from_y)?;
                self.set(button(*b), true)?;
                self.pause(30)?;
                let n = i64::from((*steps).clamp(1, 200));
                for i in 1..=n {
                    let lerp = |a: i32, b: i32| ((i64::from(a) * (n - i) + i64::from(b) * i) / n) as i32;
                    self.move_to(lerp(*from_x, *to_x), lerp(*from_y, *to_y))?;
                    self.pause(8)?;
                }
                self.pause(30)
            }
            Request::Scroll { x, y, dx, dy, modifiers } => {
                self.chord(modifiers)?;
                self.move_to(*x, *y)?;
                for (ticks, code) in [(*dx, if *dx > 0 { 7 } else { 6 }), (*dy, if *dy > 0 { 5 } else { 4 })]
                {
                    for _ in 0..ticks.unsigned_abs().min(100) {
                        self.set(Control::Button(code), true)?;
                        self.set(Control::Button(code), false)?;
                        self.pause(10)?;
                    }
                }
                Ok(())
            }
            Request::KeyCombo { keys } => {
                self.chord(keys)?;
                self.pause(20)
            }
            Request::KeyHold { keys, seconds } => {
                self.chord(keys)?;
                self.pause((seconds.clamp(0.0, 100.0) * 1000.0) as u32)
            }
            Request::Type { text, delay_ms } => self.type_text(text, delay_ms.unwrap_or(5).clamp(4, 1000)),
            _ => bail!("unsupported X11 operation"),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.controls.needs_release() && !self.poisoned.load(Ordering::Acquire) {
            self.set_deadline_raw(Some(Instant::now() + super::TEARDOWN_TIMEOUT));
            let _ = self.release_from(0);
        }
    }
}
