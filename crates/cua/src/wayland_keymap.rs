//! Read the Wayland seat's XKB map without opening a surface or taking focus.
//! Re-query for each typing operation so layout changes affect long-lived MCP
//! sessions. Only the unprivileged client connects to the user's session.

use std::{
    fs::File,
    os::unix::{fs::FileExt, net::UnixStream},
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{anyhow, ensure, Result};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use wayland_client::{
    protocol::{wl_callback, wl_keyboard, wl_registry, wl_seat},
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
};
use xkbcommon_dl as xkb;

use crate::{session, TypingMap};

pub(super) fn query() -> Result<Option<TypingMap>> {
    let env = session::hydrate();
    let Some(display) = env.get("WAYLAND_DISPLAY") else {
        return Ok(None);
    };
    let mut path = PathBuf::from(display);
    if !path.is_absolute() {
        let Some(dir) = env.get("XDG_RUNTIME_DIR") else {
            return Ok(None);
        };
        path = PathBuf::from(dir).join(path);
    }
    let probe = match UnixStream::connect(path)
        .map_err(anyhow::Error::from)
        .and_then(Probe::read)
    {
        Ok(probe) => probe,
        Err(err) => {
            log::debug!("Wayland keyboard unavailable ({err}), using US key positions");
            return Ok(None);
        }
    };
    let Some(text) = probe.keymap else { return Ok(None) };
    let Some(lib) = xkb::xkbcommon_option() else {
        log::warn!("libxkbcommon unavailable, using US key positions");
        return Ok(None);
    };
    ensure!(
        !probe.busy,
        "Wayland modifiers are pressed or latched, release them before typing"
    );
    Ok(Some(map_keys(lib, &text, probe.group, probe.locked)?))
}

#[derive(Default)]
struct Probe {
    seats: Vec<wl_seat::WlSeat>,
    synced: bool,
    keymap: Option<Vec<u8>>,
    group: Option<u32>,
    locked: u32,
    busy: bool,
}

impl Probe {
    fn read(stream: UnixStream) -> Result<Self> {
        let conn = Connection::from_socket(stream)?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut probe = Self::default();
        conn.display().get_registry(&qh, ());
        probe.sync(&conn, &mut queue, deadline)?; // globals
        probe.sync(&conn, &mut queue, deadline)?; // seat capabilities
        let [seat] = probe.seats.as_slice() else {
            return Err(anyhow!("expected one Wayland keyboard seat"));
        };
        seat.get_keyboard(&qh, ());
        probe.sync(&conn, &mut queue, deadline)?; // keymap and optional modifiers
        Ok(probe)
    }

    // EventQueue::roundtrip has no deadline. A stopped compositor must not
    // hang a client that can still talk to cuad.
    fn sync(&mut self, conn: &Connection, queue: &mut EventQueue<Self>, deadline: Instant) -> Result<()> {
        self.synced = false;
        conn.display().sync(&queue.handle(), ());
        loop {
            queue.dispatch_pending(self)?;
            if self.synced {
                return Ok(());
            }
            queue.flush()?;
            let Some(guard) = queue.prepare_read() else { continue };
            let mut fds = [PollFd::new(conn, PollFlags::IN)];
            let timeout = Timespec::try_from(deadline.saturating_duration_since(Instant::now()))?;
            ensure!(
                Instant::now() < deadline && poll(&mut fds, Some(&timeout))? > 0,
                "Wayland keyboard timed out"
            );
            guard.read()?;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Probe {
    fn event(
        s: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        s.synced = true;
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Probe {
    fn event(
        _: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == "wl_seat" {
                registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ());
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Probe {
    fn event(
        s: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            s.seats.retain(|other| other != seat);
            if caps.contains(wl_seat::Capability::Keyboard) {
                s.seats.push(seat.clone());
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Probe {
    fn event(
        s: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } if (1..=4 * 1024 * 1024).contains(&size) => {
                // Read the bounded file rather than mapping a compositor-owned fd.
                let mut text = vec![0; size as usize];
                s.keymap = File::from(fd).read_exact_at(&mut text, 0).ok().map(|()| text);
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                s.group = Some(group);
                s.locked = mods_locked;
                s.busy = mods_depressed != 0 || mods_latched != 0;
            }
            _ => {}
        }
    }
}

// The characters Request::Type uses to produce the physical keys in each
// evdev row. XKB's evdev keycodes are offset by eight from Linux input codes.
const ROWS: &[(u32, &[u8], &[u8])] = &[
    (2, b"1234567890-=", b"!@#$%^&*()_+"),
    (16, b"qwertyuiop[]", b"QWERTYUIOP{}"),
    (30, b"asdfghjkl;'`", b"ASDFGHJKL:\"~"),
    (43, b"\\zxcvbnm,./", b"|ZXCVBNM<>?"),
    (57, b" ", b" "),
    (86, b"\0", b"\0"), // ISO 102nd, no US equivalent
];

struct Keyboard<'a> {
    lib: &'a xkb::XkbCommon,
    state: *mut xkb::xkb_state,
    groups: u32,
}

impl Drop for Keyboard<'_> {
    fn drop(&mut self) {
        // SAFETY: this instance owns exactly one reference.
        unsafe { (self.lib.xkb_state_unref)(self.state) }
    }
}

impl<'a> Keyboard<'a> {
    fn compile(lib: &'a xkb::XkbCommon, text: &[u8]) -> Result<Self> {
        // SAFETY: the input lives through the compile call. Each returned
        // handle is checked and holds its own reference to its parent.
        unsafe {
            let ctx = (lib.xkb_context_new)(xkb::xkb_context_flags::XKB_CONTEXT_NO_ENVIRONMENT_NAMES);
            ensure!(!ctx.is_null(), "could not create XKB context");
            let bytes = text.strip_suffix(&[0]).unwrap_or(text);
            let map = (lib.xkb_keymap_new_from_buffer)(
                ctx,
                bytes.as_ptr().cast(),
                bytes.len(),
                xkb::xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
                xkb::xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            );
            (lib.xkb_context_unref)(ctx);
            ensure!(!map.is_null(), "invalid Wayland XKB keymap");
            let groups = (lib.xkb_keymap_num_layouts)(map);
            let state = (lib.xkb_state_new)(map);
            (lib.xkb_keymap_unref)(map);
            ensure!(!state.is_null(), "could not create XKB state");
            Ok(Self { lib, state, groups })
        }
    }

    fn key(&self, code: u32) -> u32 {
        // SAFETY: self keeps the XKB state and its keymap alive.
        unsafe { (self.lib.xkb_state_key_get_one_sym)(self.state, code + 8) }
    }

    fn select(&mut self, group: u32, locked: u32, pressed: u32) {
        // SAFETY: the XKB state is valid and exclusively owned.
        unsafe { (self.lib.xkb_state_update_mask)(self.state, pressed, 0, locked, 0, 0, group) };
    }

    fn mapping(&mut self, group: u32, locked: u32) -> TypingMap {
        self.select(group, locked, 0);
        let has_shift = self.key(42) == xkb::keysyms::Shift_L;
        let has_altgr = self.key(100) == xkb::keysyms::ISO_Level3_Shift;

        let mut result = TypingMap::default();
        result.plain.extend([('\n', '\n'), ('\t', '\t')]);
        for (shift, altgr) in [(false, false), (true, false), (false, true), (true, true)] {
            if (shift && !has_shift) || (altgr && !has_altgr) {
                continue;
            }
            // XKB core modifier bits: Shift and Mod5 (AltGr).
            let mods = u32::from(shift) | (u32::from(altgr) << 7);
            self.select(group, locked, mods);
            for &(start, normal, shifted) in ROWS {
                for (i, (&base, &upper)) in normal.iter().zip(shifted).enumerate() {
                    let sym = self.key(start + i as u32);
                    // SAFETY: the conversion accepts any keysym, returning 0 for non-text keys.
                    let code = unsafe { (self.lib.xkb_keysym_to_utf32)(sym) };
                    let Some(ch) = char::from_u32(code).filter(|c| !c.is_control()) else {
                        continue;
                    };
                    if !altgr && base != 0 {
                        result
                            .plain
                            .entry(ch)
                            .or_insert(if shift { upper } else { base } as char);
                        if !shift && matches!(ch, 'v' | 'V') {
                            result.paste_key = Some(format!("ctrl+{}", base as char));
                        }
                    } else if !result.plain.contains_key(&ch) {
                        let name = match base {
                            0 => "102nd".to_string(),
                            b' ' => "space".to_string(),
                            _ => (base as char).to_string(),
                        };
                        let shift = if shift { "shift+" } else { "" };
                        let altgr = if altgr { "altgr+" } else { "" };
                        result
                            .chords
                            .entry(ch)
                            .or_insert_with(|| format!("{shift}{altgr}{name}"));
                    }
                }
            }
        }
        // Some non-Latin layouts rely on the physical US shortcut.
        result.paste_key.get_or_insert_with(|| "ctrl+v".into());
        result
    }
}

fn map_keys(lib: &xkb::XkbCommon, text: &[u8], group: Option<u32>, locked: u32) -> Result<TypingMap> {
    let mut keyboard = Keyboard::compile(lib, text)?;
    let first = group.unwrap_or(0);
    ensure!(first < keyboard.groups, "invalid Wayland keyboard group");
    let mut result = keyboard.mapping(first, locked);
    // An unfocused wl_keyboard need not get a modifiers event. In that
    // case only trust strokes that agree across groups. Never switch the
    // user's input source to type a character.
    if group.is_none() {
        for g in 1..keyboard.groups {
            let other = keyboard.mapping(g, locked);
            result.plain.retain(|ch, key| other.plain.get(ch) == Some(key));
            result.chords.retain(|ch, key| other.chords.get(ch) == Some(key));
            if result.paste_key != other.paste_key {
                result.paste_key = None;
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::{
        proto::{Header, Reply, Request},
        type_mapped, Backend,
    };

    fn map(layouts: &str, group: Option<u32>, locked: u32) -> Option<TypingMap> {
        let lib = xkb::xkbcommon_option()?;
        let text = format!(
            r#"xkb_keymap {{
            xkb_keycodes {{ include "evdev+aliases(qwerty)" }};
            xkb_types {{ include "complete" }};
            xkb_compatibility {{ include "complete" }};
            xkb_symbols {{ include "pc+{layouts}+inet(evdev)" }};
        }};"#
        );
        Some(map_keys(lib, text.as_bytes(), group, locked).unwrap())
    }

    #[test]
    fn us_round_trip() {
        let Some(us) = map("us", None, 0) else { return };
        for c in ' '..='~' {
            assert_eq!(us.plain.get(&c), Some(&c));
        }
    }

    #[test]
    fn groups_locks_and_paste() {
        let Some(common) = map("us+de:2", None, 0) else { return };
        assert_eq!(common.plain.get(&'a'), Some(&'a'));
        assert!(!common.plain.contains_key(&'y'));
        let german = map("us+de:2", Some(1), 0).unwrap();
        assert_eq!(german.plain[&'y'], 'z');
        assert_eq!(german.plain[&'Y'], 'Z');
        assert_eq!(german.chords[&'<'], "102nd");
        assert_eq!(german.chords[&'>'], "shift+102nd");
        assert_eq!(german.chords[&'@'], "altgr+q");
        let caps = map("us", Some(0), 2).unwrap();
        assert_eq!(caps.plain[&'a'], 'A');
        assert_eq!(map("us(dvorak)", None, 0).unwrap().paste_key.as_deref(), Some("ctrl+."));
    }

    #[derive(Default)]
    struct Fake(Mutex<Vec<String>>);

    impl Backend for Fake {
        fn call(&self, req: &Request) -> Result<Reply> {
            self.0.lock().unwrap().push(match req {
                Request::Type { text, .. } => format!("keys {text}"),
                Request::KeyCombo { keys } => format!("combo {}", keys.join("+")),
                _ => panic!("unexpected request"),
            });
            Ok(Reply {
                header: Header {
                    ok: true,
                    error: None,
                    data: serde_json::Value::Null,
                    bytes: 0,
                },
                payload: Vec::new(),
            })
        }
    }

    #[test]
    fn ordered_runs() {
        let Some(fr) = map("fr", Some(0), 0) else { return };
        let fake = Fake::default();
        type_mapped(&fake, "aé1汉字@Z", Some(&fr), |_, text, chord| {
            fake.0.lock().unwrap().push(format!("paste {text} {chord}"));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            *fake.0.lock().unwrap(),
            ["keys q2!", "paste 汉字 ctrl+v", "combo altgr+0", "keys W"]
        );
    }

    #[test]
    fn ambiguous_shortcut_or_bad_input_does_not_type_a_prefix() {
        let Some(mixed) = map("us+us(dvorak):2", None, 0) else {
            return;
        };
        assert!(mixed.paste_key.is_none());
        let fake = Fake::default();
        for text in ["1界", "1\0"] {
            let result = type_mapped(&fake, text, Some(&mixed), |_, _, _| panic!("unexpected paste"));
            assert!(result.is_err());
            assert!(fake.0.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn no_keymap() {
        let fake = Fake::default();
        type_mapped(&fake, "abéàc", None, |_, text, chord| {
            fake.0.lock().unwrap().push(format!("paste {text} {chord}"));
            Ok(())
        })
        .unwrap();
        assert_eq!(*fake.0.lock().unwrap(), ["keys ab", "paste éà ctrl+v", "keys c"]);
    }

    #[test]
    fn dead_compositor_is_bounded() {
        let (stream, _idle) = UnixStream::pair().unwrap();
        assert!(Probe::read(stream).is_err());
    }

    #[test]
    #[ignore = "needs a Wayland session, reads keymap only"]
    fn actual_session() {
        let layout = query().unwrap().unwrap();
        assert_eq!(layout.plain.get(&' '), Some(&' '));
    }
}
