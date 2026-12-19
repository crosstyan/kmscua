//! One task, one selected display, one pending model decision. A worker can
//! propose an operation but has no protocol for issuing a daemon request.
mod action;
#[cfg(feature = "live-stream")]
mod feed;
mod frame;
mod seat;
pub(crate) mod skydive;
mod worker;

use std::{
    fs::OpenOptions,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use kmscua_mcp::{handedness, type_text, Backend};
use kmscua_proto::{Client, Reply, Request};
use serde_json::json;
use tokio::runtime::Runtime;

use action::Prepared;
use frame::Source;

#[derive(clap::Args, Debug)]
pub(super) struct Options {
    /// Full provider URL. The goal, JPEG and recent history will be sent here.
    #[arg(long)]
    endpoint: String,
    /// Vision model served by this endpoint.
    #[arg(long)]
    model: String,
    #[arg(long,default_value="openai-compat",value_parser=["openai-compat","responses","anthropic"])]
    provider: String,
    /// Trusted planner executable (defaults to cua-planner next to cua).
    #[arg(long)]
    worker: Option<PathBuf>,
    /// Connector name from cua displays. Shares the contents of this display.
    #[arg(long, required_unless_present = "image", conflicts_with = "image")]
    display: Option<String>,
    /// Plan from a PNG or JPEG file. No desktop access or execution.
    #[arg(long,conflicts_with_all=["execute","stream"])]
    image: Option<PathBuf>,
    /// Allow input after approving each gesture in the controlling terminal.
    #[arg(long)]
    execute: bool,
    /// Use the experimental primary-output DMA-BUF feed (requires a daemon grant).
    #[arg(long)]
    stream: bool,
    /// Raw feed rate. Only requested observations go to the model.
    #[arg(long,requires="stream",value_parser=clap::value_parser!(u8).range(1..=60))]
    fps: Option<u8>,
    /// Offer the last 1–6 seconds to GPT-6.3 Astra via client-side video_read.
    #[arg(long, requires = "stream", value_parser = clap::value_parser!(u8).range(1..=6))]
    lookback: Option<u8>,
    /// Maximum dimension of an image sent to the planner.
    #[arg(long,default_value_t=1280,value_parser=clap::value_parser!(u32).range(64..=4096))]
    max_side: u32,
    /// Maximum planner turns, including inspections and observation requests.
    #[arg(long,default_value_t=8,value_parser=clap::value_parser!(u32).range(1..=32))]
    max_steps: u32,
    /// Goal for the planner.
    prompt: String,
}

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

struct Guarded<'a> {
    client: &'a Client,
    session: &'a str,
    revision: u64,
    runtime: &'a Runtime,
    target: Focus,
}

impl Backend for Guarded<'_> {
    fn call(&self, req: &Request) -> Result<Reply> {
        if matches!(req, Request::Type { .. } | Request::KeyCombo { .. }) {
            ensure!(
                self.target.is_some(),
                "keyboard input needs a focused AT-SPI element"
            );
        }
        ensure!(
            focus(self.runtime)? == self.target,
            "focus changed during planning"
        );
        ensure!(seat::active()? == self.session, "active session changed");
        self.client.call(&Request::Guarded {
            layout_rev: self.revision,
            action: Box::new(req.clone()),
        })
    }
}

fn approve(step: u32, action: &Prepared) -> Result<()> {
    let mut tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .context("--execute requires a controlling terminal")?;
    let token = format!("approve {step}");
    writeln!(tty, "Step {step}   {}", action.summary())?;
    write!(
        tty,
        "Type {token:?} to send this gesture, or press Enter to stop > "
    )?;
    tty.flush()?;
    let mut answer = String::new();
    BufReader::new(tty).read_line(&mut answer)?;
    ensure!(answer.trim() == token, "stopped before input");
    Ok(())
}

fn dispatch(backend: &dyn Backend, hand: &handedness::Handedness, action: Prepared) -> Result<()> {
    match action {
        Prepared::Text(text) => type_text(backend, &text),
        Prepared::Input(mut req) => {
            if let Request::Click { button, .. } | Request::Drag { button, .. } = &mut req {
                *button = hand.physical(*button);
            }
            backend.call(&req)?;
            Ok(())
        }
    }
}

// Preflight and effect observation use the same region and JPEG parameters.
// A visible change lets the planner inspect the next frame. It cannot prove
// that the intended application received the gesture.
fn perform(
    action: Prepared,
    confirm: impl FnOnce(&Prepared) -> Result<()>,
    mut changed: impl FnMut() -> Result<bool>,
    submit: impl FnOnce(Prepared) -> Result<()>,
    mut wait: impl FnMut(),
) -> Result<()> {
    confirm(&action)?;
    ensure!(
        !changed()?,
        "scene changed during planning or confirmation, stopped before input"
    );
    let pointer_only = matches!(action, Prepared::Input(Request::PointerMove { .. }));
    submit(action)?;
    for _ in 0..5 {
        wait();
        if pointer_only || changed()? {
            return Ok(());
        }
    }
    bail!("gesture submitted but no visible change, stopping without retry")
}

pub(super) fn run(client: &Client, opts: &Options) -> Result<()> {
    ensure!(!opts.prompt.trim().is_empty(), "supply a goal");
    if opts.lookback.is_some() {
        ensure!(
            opts.provider == "responses" && opts.model == "gpt-6.3-astra",
            "--lookback requires --provider responses --model gpt-6.3-astra"
        );
    }
    let source = Source::open(client, opts)?;
    let mut worker = worker::Worker::start(opts)?;
    let mut history = Vec::new();
    let mut region = source.full;
    let runtime = opts.execute.then(Runtime::new).transpose()?;
    let hand = runtime.as_ref().map(|rt| rt.block_on(handedness::detect()));
    for step in 1..=opts.max_steps {
        let target = runtime.as_ref().map(focus).transpose()?.flatten();
        let frame = source.grab(region)?;
        let d = worker.plan(&opts.prompt, step, &frame, &history)?;
        source.check()?;
        if d.observe {
            ensure!(
                frame.clip.is_some(),
                "observation requests require a live lookback window"
            );
            println!("Watching  {:?}", d.summary);
            history.push(
                json!({"seq":step,"action_id":step.to_string(),"action_kind":"observe",
                "summary":d.summary,"outcome":"observed","verified":false}),
            );
            if step < opts.max_steps {
                std::thread::sleep(Duration::from_secs(1));
            }
            continue;
        }
        if d.done {
            println!("Planner reports completion  {:?}", d.summary);
            return Ok(());
        }
        if d.refused {
            bail!("planner refused  {:?}", d.summary)
        }
        if !d.clarify_question.is_empty() {
            println!("Planner asks  {:?}", d.clarify_question);
            return Ok(());
        }
        if let Some(crop) = d.inspect_roi {
            let next = crop.resolve(&frame.info)?;
            ensure!(next != region, "planner asked to inspect the same region");
            region = next;
            history.push(
                json!({"seq":step,"action_id":step.to_string(),"action_kind":"inspect_roi",
                "summary":"The next image is a crop. Use its own pixel coordinates.",
                "outcome":"cropped","verified":true}),
            );
            continue;
        }
        let action = d.action.context("planner returned no action")?;
        let prepared = action.prepare(&frame.info)?;
        let (Some(rt), Some(hand)) = (&runtime, &hand) else {
            println!("Suggested gesture  {}", prepared.summary());
            if !d.summary.is_empty() {
                println!("Planner  {:?}", d.summary);
            }
            return Ok(());
        };
        if matches!(
            prepared,
            Prepared::Text(_) | Prepared::Input(Request::KeyCombo { .. })
        ) {
            ensure!(
                target.is_some(),
                "keyboard input needs a focused AT-SPI element"
            );
        }
        let guarded = Guarded {
            client,
            session: source.session.as_deref().context("no desktop session")?,
            revision: source.revision,
            runtime: rt,
            target,
        };
        perform(
            prepared,
            |gesture| approve(step, gesture),
            || Ok(source.grab(region)?.jpeg != frame.jpeg),
            |gesture| dispatch(&guarded, hand, gesture),
            || std::thread::sleep(Duration::from_millis(150)),
        )?;
        history.push(
            json!({"seq":step,"action_id":step.to_string(),"action_kind":action.kind,
            "summary":d.summary,"outcome":"submitted","verified":false}),
        );
        region = source.full;
    }
    bail!("reached the limit of {} planner calls", opts.max_steps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kmscua_proto::Button;

    fn click() -> Prepared {
        Prepared::Input(Request::Click {
            x: 10,
            y: 20,
            button: Button::Left,
            count: 1,
            modifiers: vec![],
        })
    }

    #[test]
    fn denial_changes_and_failed_recapture_block_input() {
        for (allowed, scene) in [(false, Some(false)), (true, Some(true)), (true, None)] {
            let result = perform(
                click(),
                |_| {
                    ensure!(allowed, "declined");
                    Ok(())
                },
                || scene.context("lost display"),
                |_| panic!("unexpected input"),
                || panic!("wait before input"),
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn a_delayed_repaint_advances_and_a_quiet_screen_never_retries() {
        for repaint in [Some(3), None] {
            let mut submissions = 0;
            let mut samples = 0;
            let result = perform(
                click(),
                |_| Ok(()),
                || {
                    let changed = Some(samples) == repaint;
                    samples += 1;
                    Ok(changed)
                },
                |_| {
                    submissions += 1;
                    Ok(())
                },
                || {},
            );
            assert_eq!(result.is_ok(), repaint.is_some());
            assert_eq!(samples, repaint.unwrap_or(5) + 1);
            assert_eq!(submissions, 1);
        }
    }
}
