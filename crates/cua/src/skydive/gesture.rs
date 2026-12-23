//! Convert a Skydive command to one complete gesture. Coordinates are bound to
//! the selected scanout. The transport cannot send arbitrary cuad requests.

use super::seat;
use anyhow::{bail, ensure, Context, Result};
use kmscua_mcp::{handedness, type_text_direct};
use kmscua_proto::{read_json_frame, write_frame, Button, Client, Header, Rect, Reply, Request};
use serde::Deserialize;
use serde_json::Value;
use std::{
    io::{self, Read},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};
use tokio::runtime::Runtime;

type Focus = Option<(String, String, String)>;

#[cfg(feature = "atspi")]
fn focus(rt: &Runtime) -> Result<Focus> {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), async {
            let Ok(ui) = kmscua_mcp::atspi::Ui::connect().await else {
                return Ok(None);
            };
            ui.focus_token().await
        })
        .await
        .context("focus check timed out")?
    })
}

#[cfg(not(feature = "atspi"))]
fn focus(_: &Runtime) -> Result<Focus> {
    Ok(None)
}

type Point = (i32, i32);

/// Desktop pixels, logical buttons and Linux key names. An omitted position
/// requires a successful earlier gesture on the same display.
#[derive(Debug, PartialEq)]
pub(crate) enum Gesture {
    Move {
        x: i32,
        y: i32,
    },
    Click {
        at: Option<Point>,
        button: Button,
        count: u32,
    },
    Drag {
        from: Option<Point>,
        to: Point,
        button: Button,
    },
    /// Wheel detents, positive right and down.
    Scroll {
        at: Option<Point>,
        dx: i32,
        dy: i32,
    },
    Keys(Vec<String>),
    Text(String),
}

#[derive(Deserialize)]
struct Pixel {
    x: f64,
    y: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    x: Option<f64>,
    y: Option<f64>,
    absolute: Option<bool>,
    relative: Option<bool>,
    at: Option<Pixel>,
    from: Option<Pixel>,
    to: Option<Pixel>,
    dx: Option<f64>,
    dy: Option<f64>,
    button: Option<&'a str>,
    action: Option<&'a str>,
    key: Option<&'a str>,
    character: Option<&'a str>,
    name: Option<&'a str>,
    text: Option<&'a str>,
    #[serde(rename = "timestamp")]
    _timestamp: Option<u64>,
    #[serde(rename = "task_id")]
    _task_id: Option<&'a str>,
}

fn axis(value: f64, video: u32, desktop: u32, origin: i32) -> Result<i32> {
    ensure!(
        (0.0..f64::from(video)).contains(&value),
        "point outside video"
    );
    let offset = (value * f64::from(desktop) / f64::from(video)).round();
    ensure!(offset < f64::from(desktop), "point outside selected output");
    i32::try_from(i64::from(origin) + offset as i64).context("desktop coordinate overflow")
}

fn detents(px: Option<f64>) -> Result<i32> {
    // OpenDyv uses 120 pixels per wheel tick, including a minimum tick for
    // fractional scrolls. Apply the same gesture bound as the live controller.
    let px = px.unwrap_or_default();
    ensure!(px.abs() <= 6000.0, "scroll exceeds 50 wheel detents");
    let ticks = (px / 120.0).round() as i32;
    Ok(if ticks == 0 && px != 0.0 {
        px.signum() as i32
    } else {
        ticks
    })
}

impl Gesture {
    pub(crate) fn parse(value: &Value, video_size: (u32, u32), region: Rect) -> Result<Self> {
        let cmd = Command::deserialize(value).context("invalid computer command")?;
        let kind = cmd.kind.strip_prefix("computer.").unwrap_or(cmd.kind);
        ensure!(
            cmd.relative != Some(true) && cmd.absolute != Some(false),
            "relative coordinates unsupported"
        );
        let point = |p: Pixel| -> Result<Point> {
            Ok((
                axis(p.x, video_size.0, region.width, region.x)?,
                axis(p.y, video_size.1, region.height, region.y)?,
            ))
        };
        let at = match (cmd.at, cmd.x, cmd.y) {
            (p, None, None) => p,
            (None, Some(x), Some(y)) => Some(Pixel { x, y }),
            _ => bail!("expected a single complete position"),
        }
        .map(point)
        .transpose()?;
        let button = match cmd.button.unwrap_or("left").to_ascii_lowercase().as_str() {
            "left" => Button::Left,
            "right" => Button::Right,
            "middle" => Button::Middle,
            _ => bail!("unknown mouse button"),
        };
        ensure!(
            kind == "drag" || (cmd.from.is_none() && cmd.to.is_none()),
            "unexpected drag endpoints"
        );
        ensure!(
            kind == "click" || cmd.action.is_none(),
            "unexpected mouse action"
        );
        ensure!(
            matches!(kind, "click" | "drag") || cmd.button.is_none(),
            "unexpected mouse button"
        );
        ensure!(
            !matches!(kind, "press" | "hotkey" | "text") || at.is_none(),
            "cannot target a keyboard command by position"
        );
        Ok(match kind {
            "move" => {
                let (x, y) = at.context("missing move position")?;
                Self::Move { x, y }
            }
            "click" => Self::Click {
                at,
                button,
                count: match cmd.action.unwrap_or("single").to_ascii_lowercase().as_str() {
                    "click" | "single" => 1,
                    "double" => 2,
                    "triple" => 3,
                    _ => bail!("unsupported click action"),
                },
            },
            "drag" => {
                ensure!(
                    cmd.to.is_none() || at.is_none(),
                    "ambiguous drag destination"
                );
                Self::Drag {
                    from: cmd.from.map(point).transpose()?,
                    to: cmd
                        .to
                        .map(point)
                        .transpose()?
                        .or(at)
                        .context("missing drag destination")?,
                    button,
                }
            }
            "scroll" => {
                let (dx, dy) = (detents(cmd.dx)?, detents(cmd.dy)?);
                ensure!(dx != 0 || dy != 0, "empty scroll");
                Self::Scroll { at, dx, dy }
            }
            "press" => Self::Keys(chord(
                cmd.key.or(cmd.character).context("missing key")?,
                false,
            )?),
            "hotkey" => Self::Keys(chord(
                cmd.name.or(cmd.key).context("missing hotkey")?,
                true,
            )?),
            "text" => {
                let text = cmd.text.context("missing text")?;
                ensure!(
                    (1..=256).contains(&text.chars().count()),
                    "expected 1-256 characters"
                );
                // Submitting or moving focus requires a separate guarded key.
                ensure!(
                    !text.chars().any(char::is_control),
                    "control character in text"
                );
                Self::Text(text.to_owned())
            }
            _ => bail!("unsupported computer command"),
        })
    }
}

fn chord(raw: &str, hotkey: bool) -> Result<Vec<String>> {
    ensure!((1..=128).contains(&raw.len()), "invalid key sequence");
    let raw = if raw == " " { "space" } else { raw.trim() };
    let lower = raw.to_ascii_lowercase();
    if lower == "spotlight" {
        return Ok(vec!["super".into()]);
    }
    let mut parts = lower.split('+').map(str::trim);
    let key = parts.next_back().context("missing key")?;
    let mut keys = Vec::new();
    for modifier in parts {
        ensure!(hotkey, "press expects one key");
        if key == "space" && matches!(modifier, "cmd" | "command") {
            ensure!(
                lower.matches('+').count() == 1,
                "unsupported launcher modifiers"
            );
            return Ok(vec!["super".into()]);
        }
        let modifier = match modifier {
            "cmd" | "command" if key == "tab" => "alt",
            "ctrl" | "control" | "cmd" | "command" => "ctrl",
            "alt" | "option" => "alt",
            "super" | "win" | "meta" => "super",
            "shift" => "shift",
            _ => bail!("unsupported hotkey modifier"),
        };
        ensure!(!keys.iter().any(|k| k == modifier), "duplicate modifier");
        keys.push(modifier.to_owned());
    }
    let key = match key {
        "win" | "meta" | "super" if keys.is_empty() => "super",
        "return" => "enter",
        "esc" => "escape",
        "ins" => "insert",
        "del" => "delete",
        "arrowup" => "up",
        "arrowdown" => "down",
        "arrowleft" => "left",
        "arrowright" => "right",
        "page_up" => "pageup",
        "page_down" => "pagedown",
        "enter" | "escape" | "tab" | "space" | "backspace" | "delete" | "insert" | "up"
        | "down" | "left" | "right" | "home" | "end" | "pageup" | "pagedown" | "minus"
        | "equal" | "comma" | "period" | "slash" | "menu" | "f1" | "f2" | "f3" | "f4" | "f5"
        | "f6" | "f7" | "f8" | "f9" | "f10" | "f11" | "f12" => key,
        "plus" => {
            if !keys.iter().any(|k| k == "shift") {
                keys.push("shift".into());
            }
            "equal"
        }
        k if k.len() == 1
            && (k.as_bytes()[0].is_ascii_alphanumeric() || "-=[];',./`\\".contains(k)) =>
        {
            k
        }
        _ => bail!("unsupported key"),
    };
    let paste = (key == "v" && keys.iter().any(|k| k == "ctrl"))
        || (key == "insert" && keys.iter().any(|k| k == "shift"));
    ensure!(!paste, "clipboard paste unavailable");
    keys.push(key.to_owned());
    Ok(keys)
}

#[derive(Clone, PartialEq)]
enum Target {
    App((String, String, String)),
    Overview,
}

pub(crate) struct Executor<'a> {
    client: &'a Client,
    session: String,
    revision: u64,
    gnome: bool,
    region: Rect,
    runtime: Runtime,
    hand: handedness::Handedness,
    cursor: Option<Point>,
    target: Option<Target>,
    observed: Option<Target>,
}

impl<'a> Executor<'a> {
    #[cfg(feature = "live-stream")]
    pub(crate) fn new(
        client: &'a Client,
        session: &str,
        revision: u64,
        gnome: bool,
        region: Rect,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let hand = runtime.block_on(handedness::detect());
        Ok(Self {
            client,
            session: session.into(),
            revision,
            gnome,
            region,
            runtime,
            hand,
            cursor: None,
            target: None,
            observed: None,
        })
    }

    /// A takeover invalidates all implicit destinations.
    pub(crate) fn clear(&mut self) {
        self.cursor = None;
        self.target = None;
        self.observed = None;
    }

    /// An unavailable focus token blocks keyboard input, but pointer
    /// navigation and the GNOME launcher can still establish a target.
    pub(crate) fn observe(&mut self) {
        self.observed = self.target().ok().flatten();
    }

    fn position(&self, at: Option<Point>) -> Result<Point> {
        let (x, y) = at.or(self.cursor).context("move to a position first")?;
        let r = self.region;
        ensure!(
            (0..i64::from(r.width)).contains(&(i64::from(x) - i64::from(r.x)))
                && (0..i64::from(r.height)).contains(&(i64::from(y) - i64::from(r.y))),
            "position outside selected output"
        );
        Ok((x, y))
    }

    // Shell search may leave the underlying application marked active in
    // AT-SPI. Verify the real overview immediately before each chunk.
    fn target(&self) -> Result<Option<Target>> {
        if self.gnome {
            #[cfg(feature = "dbus")]
            if self
                .runtime
                .block_on(async {
                    tokio::time::timeout(Duration::from_secs(1), async {
                        let conn = zbus::Connection::session().await?;
                        let shell = zbus::Proxy::new(
                            &conn,
                            "org.gnome.Shell",
                            "/org/gnome/Shell",
                            "org.gnome.Shell",
                        )
                        .await?;
                        shell.get_property::<bool>("OverviewActive").await
                    })
                    .await
                })
                .context("GNOME overview check timed out")??
            {
                return Ok(Some(Target::Overview));
            }
            #[cfg(not(feature = "dbus"))]
            bail!("GNOME keyboard input needs D-Bus");
        }
        Ok(focus(&self.runtime)?.map(Target::App))
    }

    fn submit(&self, request: Request, cancelled: &dyn Fn() -> bool) -> Result<()> {
        ensure!(seat::active()? == self.session, "active session changed");
        ensure!(!cancelled(), "gesture cancelled");
        let socket = UnixStream::connect(self.client.socket_path())?;
        guarded(socket, self.revision, request, cancelled)
    }
}

impl Gesture {
    pub(crate) fn execute(&self, e: &mut Executor<'_>, cancelled: &dyn Fn() -> bool) -> Result<()> {
        ensure!(!cancelled(), "gesture cancelled");
        let (request, end) = match self {
            Self::Move { x, y } => {
                let (x, y) = e.position(Some((*x, *y)))?;
                (Request::PointerMove { x, y }, (x, y))
            }
            Self::Click { at, button, count } => {
                let (x, y) = e.position(*at)?;
                (
                    Request::Click {
                        x,
                        y,
                        button: e.hand.physical(*button),
                        count: *count,
                        modifiers: vec![],
                    },
                    (x, y),
                )
            }
            Self::Drag { from, to, button } => {
                let (from_x, from_y) = e.position(*from)?;
                let (to_x, to_y) = e.position(Some(*to))?;
                (
                    Request::Drag {
                        from_x,
                        from_y,
                        to_x,
                        to_y,
                        steps: 16,
                        button: e.hand.physical(*button),
                        modifiers: vec![],
                    },
                    *to,
                )
            }
            Self::Scroll { at, dx, dy } => {
                let (x, y) = e.position(*at)?;
                (
                    Request::Scroll {
                        x,
                        y,
                        dx: *dx,
                        dy: *dy,
                        modifiers: vec![],
                    },
                    (x, y),
                )
            }
            Self::Keys(_) | Self::Text(_) => return self.keyboard(e, cancelled),
        };
        e.submit(request, cancelled)?;
        e.cursor = Some(end);
        if matches!(self, Self::Click { .. } | Self::Drag { .. }) {
            e.target = None;
        }
        Ok(())
    }

    fn keyboard(&self, e: &mut Executor<'_>, cancelled: &dyn Fn() -> bool) -> Result<()> {
        let launcher = e.gnome && matches!(self, Self::Keys(k) if k == &["super"]);
        let target = e.target()?;
        ensure!(launcher || target.is_some(), "no focused keyboard target");
        ensure!(
            launcher || e.observed == target,
            "focus changed since capture"
        );
        ensure!(
            launcher || e.target.is_none() || e.target == target,
            "keyboard focus changed"
        );
        let send = |request| {
            ensure!(!cancelled(), "gesture cancelled");
            ensure!(e.target()? == target, "keyboard focus changed");
            e.submit(request, cancelled)
        };
        match self {
            Self::Text(text) => {
                for req in type_text_direct(text)? {
                    if let Request::Type { text, .. } = req {
                        // These are physical US key positions, always ASCII.
                        for chunk in text.as_bytes().chunks(16) {
                            send(Request::Type {
                                text: std::str::from_utf8(chunk)?.into(),
                                delay_ms: None,
                            })?;
                        }
                    } else {
                        send(req)?;
                    }
                }
                e.target = target;
            }
            Self::Keys(keys) => {
                send(Request::KeyCombo { keys: keys.clone() })?;
                // After opening Activities, never type into the previous app
                // while waiting for the shell to finish taking focus.
                e.target = if launcher && target != Some(Target::Overview) {
                    Some(Target::Overview)
                } else if (keys.len() == 1
                    && !matches!(keys[0].as_str(), "enter" | "tab" | "escape" | "super"))
                    || matches!(keys.as_slice(), [modifier, key] if modifier == "ctrl" && matches!(key.as_str(), "a" | "c" | "x" | "z"))
                {
                    target
                } else {
                    None
                };
            }
            _ => unreachable!(),
        }
        Ok(())
    }
}

// A dropped request socket tells cuad to unwind its own held inputs. Poll the
// cancellation flag even while waiting for a partially received frame.
fn guarded(
    mut socket: UnixStream,
    revision: u64,
    action: Request,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    let frame = serde_json::to_vec(&Request::Guarded {
        layout_rev: revision,
        action: Box::new(action),
    })?;
    socket.set_read_timeout(Some(Duration::from_millis(10)))?;
    socket.set_write_timeout(Some(Duration::from_millis(200)))?;
    ensure!(!cancelled(), "gesture cancelled");
    write_frame(&mut socket, &frame, &[])?;
    let deadline = Instant::now() + Duration::from_secs(8);
    struct Reader<'a>(UnixStream, Instant, &'a dyn Fn() -> bool);
    impl Read for Reader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                if (self.2)() {
                    return Err(io::Error::other("gesture cancelled"));
                }
                if Instant::now() >= self.1 {
                    return Err(io::Error::other("gesture timed out"));
                }
                match self.0.read(buf) {
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue
                    }
                    result => return result,
                }
            }
        }
    }
    let header: Header =
        serde_json::from_slice(&read_json_frame(&mut Reader(socket, deadline, cancelled))?)?;
    ensure!(header.bytes == 0, "unexpected gesture payload");
    Reply {
        header,
        payload: vec![],
    }
    .into_result()?;
    ensure!(!cancelled(), "gesture cancelled");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};

    const REGION: Rect = Rect {
        x: -300,
        y: 40,
        width: 300,
        height: 200,
    };
    fn parse(value: Value) -> Result<Gesture> {
        Gesture::parse(&value, (200, 100), REGION)
    }

    #[test]
    fn maps_video_pixels_and_wheel_units() -> Result<()> {
        assert_eq!(
            parse(json!({"type":"computer.move","x":0,"y":0}))?,
            Gesture::Move { x: -300, y: 40 }
        );
        assert_eq!(
            parse(
                json!({"type":"click","button":"right","action":"double","at":{"x":100,"y":10.5}})
            )?,
            Gesture::Click {
                at: Some((-150, 61)),
                button: Button::Right,
                count: 2
            }
        );
        assert_eq!(
            parse(json!({"type":"drag","from":[0,5],"to":{"x":199,"y":99}}))?,
            Gesture::Drag {
                from: Some((-300, 50)),
                to: (-1, 238),
                button: Button::Left
            }
        );
        assert_eq!(
            parse(json!({"type":"scroll","dx":1,"dy":-240}))?,
            Gesture::Scroll {
                at: None,
                dx: 1,
                dy: -2
            }
        );
        Ok(())
    }

    #[test]
    fn normalizes_linux_shortcuts() -> Result<()> {
        for (request, keys) in [
            (
                json!({"type":"computer.press","key":"Return"}),
                vec!["enter"],
            ),
            (json!({"type":"press","character":" "}), vec!["space"]),
            (json!({"type":"hotkey","name":"spotlight"}), vec!["super"]),
            (
                json!({"type":"hotkey","name":"Command+Space"}),
                vec!["super"],
            ),
            (json!({"type":"hotkey","key":"cmd+tab"}), vec!["alt", "tab"]),
            (
                json!({"type":"hotkey","key":"cmd+shift+s"}),
                vec!["ctrl", "shift", "s"],
            ),
            (
                json!({"type":"hotkey","name":"meta+ArrowUp"}),
                vec!["super", "up"],
            ),
            (
                json!({"type":"hotkey","key":"ctrl+plus"}),
                vec!["ctrl", "shift", "equal"],
            ),
        ] {
            assert_eq!(
                parse(request)?,
                Gesture::Keys(keys.into_iter().map(str::to_owned).collect())
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_partial_unsupported_and_unsafe_gestures() {
        for request in [
            json!({"type":"hold","key":"s"}),
            json!({"type":"release"}),
            json!({"type":"press","key":"ctrl+v"}),
            json!({"type":"press","key":"a","modifiers":["shift"]}),
            json!({"type":"text","at":[3,6],"text":"hey"}),
            json!({"type":"hotkey","name":"cmd+v"}),
            json!({"type":"hotkey","name":"cmd+shift+space"}),
            json!({"type":"hotkey","name":"shift+insert"}),
            json!({"type":"hotkey","name":"fn+s"}),
            json!({"type":"hotkey","name":"a+b"}),
            json!({"type":"hotkey","name":"Ctrl+cmd+t"}),
            json!({"type":"text","text":"help\n"}),
            json!({"type":"text","text":"a".repeat(257)}),
            json!({"type":"move","x":-1,"y":2}),
            json!({"type":"move","x":10,"y":2,"relative":true}),
            json!({"type":"click","button":"extra"}),
            json!({"type":"click","action":"down"}),
            json!({"type":"click","x":10}),
            json!({"type":"click","x":0,"y":0,"at":[3,4]}),
            json!({"type":"drag","from":[0,0],"to":[200,0]}),
            json!({"type":"drag","from":[0,100],"to":[0,0]}),
            json!({"type":"scroll","dx":-6001}),
        ] {
            assert!(parse(request.clone()).is_err(), "{request}");
        }
        assert!(axis(f64::NAN, 1, 1, 0).is_err());
        assert!(axis(1.0, 2, 2, i32::MAX).is_err());
    }

    #[test]
    fn takeover_forgets_implicit_targets() {
        let client = Client::new("/not-used");
        let mut executor = Executor {
            client: &client,
            session: "test".into(),
            revision: 4,
            gnome: false,
            region: REGION,
            runtime: tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap(),
            hand: handedness::Handedness::normal("test"),
            cursor: Some((-1, 100)),
            target: Some(Target::Overview),
            observed: Some(Target::Overview),
        };
        assert_eq!(executor.position(None).unwrap(), (-1, 100));
        assert!(executor.position(Some((0, 100))).is_err());
        executor.clear();
        assert!(executor.position(None).is_err());
        assert!(executor.target.is_none() && executor.observed.is_none());
    }

    #[test]
    fn cancellation_drops_guarded_socket_during_partial_reply() -> Result<()> {
        let (socket, mut server) = UnixStream::pair()?;
        let cancelled = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                guarded(socket, 7, Request::PointerMove { x: 10, y: 20 }, &|| {
                    cancelled.load(Ordering::Acquire)
                })
            });
            let request: Request =
                serde_json::from_slice(&read_json_frame(&mut server).unwrap()).unwrap();
            assert!(matches!(request, Request::Guarded { layout_rev: 7, .. }));
            server.write_all(&[12, 0, 0, 0, b'{']).unwrap();
            cancelled.store(true, Ordering::Release);
            let error = worker.join().unwrap().unwrap_err();
            assert!(format!("{error:#}").contains("cancelled"));
            // Unread reply bytes cause a reset instead of a clean EOF.
            match server.read(&mut [0]) {
                Ok(n) => assert_eq!(n, 0),
                Err(err) => assert_eq!(err.kind(), io::ErrorKind::ConnectionReset),
            }
        });
        Ok(())
    }
}
