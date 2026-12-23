use super::*;
use kmscua_proto::{sample_stroke, PenPoint};

pub(super) fn build_pen(name: &str, desktop: Rect) -> Option<VirtualDevice> {
    match create_pen(name, desktop) {
        Ok(pen) => Some(pen),
        Err(e) => {
            log::warn!("tablet unavailable: {e:#}");
            None
        }
    }
}

impl<D: Device> Input<D> {
    pub fn pen_gesture(
        &mut self,
        points: &[PenPoint],
        eraser: bool,
        smooth: bool,
        duration: Option<f32>,
        modifiers: &[String],
    ) -> Result<()> {
        let samples = sample_stroke(points, smooth, duration)?;
        for (i, p) in points.iter().enumerate() {
            if self.clamp(p.x, p.y) != (p.x, p.y) {
                bail!("points[{i}] ({}, {}) outside desktop", p.x, p.y);
            }
        }
        let codes = if modifiers.is_empty() {
            Vec::new()
        } else {
            keymap::parse_combo(modifiers)
                .ok_or_else(|| anyhow!("unknown modifier in {modifiers:?}"))?
        };
        self.pause(Duration::ZERO)?;
        let mut pen = self
            .pen
            .take()
            .context("no uinput tablet available, check cuad logs")?;
        let tool = if eraser {
            KeyCode::BTN_TOOL_RUBBER
        } else {
            KeyCode::BTN_TOOL_PEN
        };

        self.motion.0.lock().unwrap().last = None;

        let mut lift = Ok(());
        let result = approach(
            &mut pen,
            self.client.as_ref(),
            points[0],
            tool,
            self.desktop,
        )
        .and_then(|hover| {
            self.with_pressed(
                codes.into_iter().map(Control::Key),
                Duration::from_millis(12),
                |input| {
                    let (contact, stroke) = hover.draw(input.client.as_ref(), &samples);
                    let hover = match contact.lift() {
                        Ok(hover) => hover,
                        Err(e) => {
                            lift = Err(e);
                            return stroke;
                        }
                    };
                    stroke?;
                    hover.retreat(
                        input.client.as_ref(),
                        input.desktop,
                        points.last().unwrap().x,
                    )
                },
            )
        });

        let out = release(&mut pen, &[key(tool, 0)]);
        lift.and(out).context("release pen, tablet disconnected")?;
        self.pen = Some(pen);
        result
    }
}

fn release(pen: &mut impl Device, frame: &[InputEvent]) -> std::io::Result<()> {
    pen.emit(frame).or_else(|_| pen.emit(frame))
}

fn key(code: KeyCode, value: i32) -> InputEvent {
    InputEvent::new_now(EventType::KEY.0, code.0, value)
}

fn abs(code: AbsoluteAxisCode, value: i32) -> InputEvent {
    InputEvent::new_now(EventType::ABSOLUTE.0, code.0, value)
}

fn pressure(p: PenPoint) -> InputEvent {
    abs(
        AbsoluteAxisCode::ABS_PRESSURE,
        (p.pressure * 4095.0).round() as i32,
    )
}

fn hover_x(desktop: Rect, x: i32, offset: i32) -> InputEvent {
    let value = if x.abs_diff(desktop.x) >= 6 {
        x - offset
    } else {
        x.saturating_add(offset)
            .min(desktop.x + desktop.width as i32 - 1)
    };
    abs(AbsoluteAxisCode::ABS_X, value)
}

struct Hover<'a, D>(&'a mut D);
#[must_use]
struct Contact<'a, D>(&'a mut D);

impl<'a, D: Device> Hover<'a, D> {
    fn draw(
        self,
        socket: Option<&UnixStream>,
        samples: &[(Duration, PenPoint)],
    ) -> (Contact<'a, D>, Result<()>) {
        let result = emit_stroke(self.0, socket, samples);
        (Contact(self.0), result)
    }

    fn retreat(self, socket: Option<&UnixStream>, desktop: Rect, x: i32) -> Result<()> {
        for offset in [2, 4, 6] {
            wait(socket, Duration::from_millis(12))?;
            self.0
                .emit(&[
                    hover_x(desktop, x, offset),
                    abs(AbsoluteAxisCode::ABS_DISTANCE, 10 + offset),
                ])
                .context("pen retreat")?;
        }
        Ok(())
    }
}

fn approach<'a, D: Device>(
    pen: &'a mut D,
    socket: Option<&UnixStream>,
    p: PenPoint,
    tool: KeyCode,
    desktop: Rect,
) -> Result<Hover<'a, D>> {
    pen.emit(&[
        key(tool, 1),
        hover_x(desktop, p.x, 6),
        abs(AbsoluteAxisCode::ABS_Y, p.y),
        abs(AbsoluteAxisCode::ABS_TILT_X, p.tilt_x),
        abs(AbsoluteAxisCode::ABS_TILT_Y, p.tilt_y),
        abs(AbsoluteAxisCode::ABS_DISTANCE, 10),
        abs(AbsoluteAxisCode::ABS_PRESSURE, 0),
    ])
    .context("pen hover")?;
    for offset in [4, 2, 0] {
        wait(socket, Duration::from_millis(12))?;
        pen.emit(&[
            hover_x(desktop, p.x, offset),
            abs(AbsoluteAxisCode::ABS_DISTANCE, 3 + offset),
        ])
        .context("pen approach")?;
    }
    wait(socket, Duration::from_millis(20))?;
    Ok(Hover(pen))
}

impl<'a, D: Device> Contact<'a, D> {
    fn lift(self) -> std::io::Result<Hover<'a, D>> {
        release(
            self.0,
            &[
                key(KeyCode::BTN_TOUCH, 0),
                abs(AbsoluteAxisCode::ABS_PRESSURE, 0),
                abs(AbsoluteAxisCode::ABS_DISTANCE, 10),
            ],
        )?;
        Ok(Hover(self.0))
    }
}

fn emit_stroke(
    pen: &mut impl Device,
    socket: Option<&UnixStream>,
    samples: &[(Duration, PenPoint)],
) -> Result<()> {
    pen.emit(&[
        key(KeyCode::BTN_TOUCH, 1),
        abs(AbsoluteAxisCode::ABS_DISTANCE, 0),
        pressure(samples[0].1),
    ])
    .context("pen down")?;
    if samples.len() == 1 {
        return wait(socket, Duration::from_millis(40));
    }

    wait(socket, Duration::from_millis(16))?;
    let start = Instant::now();
    for &(at, p) in &samples[1..] {
        wait(socket, at.saturating_sub(start.elapsed()))?;
        pen.emit(&[
            abs(AbsoluteAxisCode::ABS_X, p.x),
            abs(AbsoluteAxisCode::ABS_Y, p.y),
            pressure(p),
            abs(AbsoluteAxisCode::ABS_TILT_X, p.tilt_x),
            abs(AbsoluteAxisCode::ABS_TILT_Y, p.tilt_y),
        ])
        .context("pen motion")?;
    }
    wait(socket, Duration::from_millis(20))
}

fn create_pen(name: &str, desktop: Rect) -> Result<VirtualDevice> {
    let w = desktop.width.max(1) as i32;
    let h = desktop.height.max(1) as i32;
    let abs_x = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_X,
        AbsInfo::new(0, desktop.x, desktop.x + w - 1, 0, 0, 10),
    );
    let abs_y = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_Y,
        AbsInfo::new(0, desktop.y, desktop.y + h - 1, 0, 0, 10),
    );
    let pressure = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_PRESSURE,
        AbsInfo::new(0, 0, 4095, 0, 0, 1),
    );
    let tilt_x = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_TILT_X,
        AbsInfo::new(0, -64, 63, 0, 0, 57),
    );
    let tilt_y = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_TILT_Y,
        AbsInfo::new(0, -64, 63, 0, 0, 57),
    );
    let distance = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_DISTANCE,
        AbsInfo::new(0, 0, 63, 0, 0, 1),
    );
    let keys = AttributeSet::from_iter([
        KeyCode::BTN_TOOL_PEN,
        KeyCode::BTN_TOOL_RUBBER,
        KeyCode::BTN_TOUCH,
        KeyCode::BTN_STYLUS,
        KeyCode::BTN_STYLUS2,
    ]);
    let props = AttributeSet::from_iter([PropType::DIRECT]);
    VirtualDevice::builder()
        .context("uinput builder (is /dev/uinput present and writable?)")?
        .name(name)
        .with_properties(&props)?
        .with_absolute_axis(&abs_x)?
        .with_absolute_axis(&abs_y)?
        .with_absolute_axis(&pressure)?
        .with_absolute_axis(&tilt_x)?
        .with_absolute_axis(&tilt_y)?
        .with_absolute_axis(&distance)?
        .with_keys(&keys)?
        .build()
        .context("create uinput pen")
}
