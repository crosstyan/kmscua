//! One task, one selected display (or private desktop), autonomous vision-action loop.
//! A worker proposes operations over JSONL and has no protocol for issuing daemon requests.

mod action;
pub(crate) mod config;
mod control;
pub(crate) mod decide;
#[cfg(feature = "live-stream")]
mod feed;
mod frame;
mod luma;
mod overlay;
mod seat;
pub(crate) mod skydive;
mod worker;

use std::{
    path::{Path, PathBuf},
    sync::Weak,
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use kmscua_mcp::{handedness, type_text, Backend};
use kmscua_proto::{Client, Rect, Reply, Request};
use serde_json::json;
use tokio::runtime::Runtime;

use action::Prepared;
use config::LoadedConfig;
use control::Control;
use frame::Source;
use luma::LumaGrid;
use overlay::{Overlay, OverlayMode};
use worker::{Question, Worker, WorkerConfig};

const SETTLE_POLLS: usize = 6;
const SETTLE_INTERVAL: Duration = Duration::from_millis(150);
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(500);
const WATCH_THRESHOLD: f64 = 0.70;
const DONE_VERIFY_THRESHOLD: f64 = 0.50;
const MAX_VERIFIER_OVERRIDES: u32 = 2;

#[derive(clap::Args, Debug)]
pub(crate) struct Options {
    /// Path to providers.toml (or KMSCUA_CONFIG).
    #[arg(long, env = "KMSCUA_CONFIG", value_name = "PATH")]
    config: Option<PathBuf>,
    /// Full provider URL (optional; defaults to provider config or protocol standard URL).
    #[arg(long)]
    endpoint: Option<String>,
    /// Vision model or `provider/model` selector (defaults from [roles].planner when omitted).
    #[arg(long)]
    model: Option<String>,
    /// Provider name (from providers.toml or built-in openai-compat|responses|anthropic|gemini|openai).
    #[arg(long)]
    provider: Option<String>,
    /// Trusted planner executable (defaults to resolved cua-planner).
    #[arg(long)]
    worker: Option<PathBuf>,
    /// Connector name from `cua displays`. Shares the contents of this display.
    #[arg(long, conflicts_with = "image")]
    display: Option<String>,
    /// Plan from a PNG or JPEG file. No desktop access or execution.
    #[arg(long, conflicts_with_all = ["execute", "stream", "overlay", "takeover"])]
    image: Option<PathBuf>,
    /// Execute proposed actions directly on the selected display or private desktop.
    #[arg(long)]
    execute: bool,
    /// Use the experimental primary-output DMA-BUF feed (requires a daemon grant).
    #[arg(long)]
    stream: bool,
    /// Raw feed rate. Only requested observations go to the model.
    #[arg(long, requires = "stream", value_parser = clap::value_parser!(u8).range(1..=60))]
    fps: Option<u8>,
    /// Offer the last 1–6 seconds to GPT-6.3 Astra via client-side video_read.
    #[arg(long, requires = "stream", value_parser = clap::value_parser!(u8).range(1..=6))]
    lookback: Option<u8>,
    /// Maximum dimension of an image sent to the planner.
    #[arg(long, default_value_t = 1280, value_parser = clap::value_parser!(u32).range(64..=4096))]
    max_side: u32,
    /// Maximum planner turns, including inspections and observation requests.
    #[arg(long, default_value_t = 32, value_parser = clap::value_parser!(u32).range(1..=256))]
    max_steps: u32,
    /// L1 decision provider name or `provider/model` for --watch triggers and done verification.
    #[arg(long)]
    decider: Option<String>,
    /// Override the L1 decider model.
    #[arg(long)]
    decider_model: Option<String>,
    /// Override the L1 decider endpoint URL.
    #[arg(long)]
    decider_endpoint: Option<String>,
    /// Wait until this visual condition is met (via L1 decider) before proceeding.
    #[arg(long, value_name = "CONDITION")]
    watch: Option<String>,
    /// Exit 0 once --watch triggers without invoking the planner.
    #[arg(long, requires = "watch")]
    watch_only: bool,
    /// Accept follow-ups, :pause, :resume [instruction], and :stop on stdin.
    #[arg(long)]
    interactive: bool,
    /// GNOME Shell controls or visible action highlights on a physical display.
    #[arg(long)]
    overlay: Option<OverlayMode>,
    /// Pause automatically on physical seat0 input activity.
    #[arg(long)]
    takeover: bool,
    /// Goal for the planner (optional when --watch-only is set).
    prompt: Option<String>,
}

type Focus = Option<(String, String, String)>;

#[cfg(feature = "atspi")]
pub(crate) fn focus(rt: &Runtime) -> Result<Focus> {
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
pub(crate) fn focus(_: &Runtime) -> Result<Focus> {
    Ok(None)
}

fn collect_focus(source: &Source<'_>, runtime: Option<&Runtime>) -> Option<String> {
    if let Some(priv_desk) = source.private_desktop() {
        return priv_desk
            .focused()
            .and_then(Result::ok)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }
    if source.is_static_file() {
        return None;
    }
    #[cfg(feature = "atspi")]
    if let Some(rt) = runtime {
        let text = rt.block_on(async {
            tokio::time::timeout(Duration::from_millis(800), async {
                let ui = kmscua_mcp::atspi::Ui::connect().await.ok()?;
                ui.get_focused().await.ok()
            })
            .await
            .ok()
            .flatten()
        });
        return text
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }
    #[cfg(not(feature = "atspi"))]
    let _ = runtime;
    None
}

/// Physical seat0 execution wrapper: validates seat0 and `layout_rev` on `cuad`,
/// without blocking keyboard input on AT-SPI focus.
struct PhysicalGuarded<'a> {
    client: &'a Client,
    session: &'a str,
    revision: u64,
}

impl Backend for PhysicalGuarded<'_> {
    fn call(&self, req: &Request) -> Result<Reply> {
        ensure!(seat::active()? == self.session, "active session changed");
        self.client.call(&Request::Guarded {
            layout_rev: self.revision,
            action: Box::new(req.clone()),
        })
    }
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

/// Outcome of polling the screen via L0 luma grid after an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SettleResult {
    changed_cells: usize,
    polls: usize,
}

fn settle_after_action(
    before: &LumaGrid,
    mut grab_grid: impl FnMut() -> Result<LumaGrid>,
    mut wait: impl FnMut(),
    mut should_stop: impl FnMut() -> bool,
) -> Result<SettleResult> {
    let mut last = before.clone();
    let mut changed_cells = 0usize;
    let mut polls = 0usize;
    for poll_idx in 0..SETTLE_POLLS {
        wait();
        if should_stop() {
            break;
        }
        polls += 1;
        let curr = grab_grid()?;
        let since_before = LumaGrid::diff(before, &curr, luma::DEFAULT_THRESHOLD);
        let step_delta = LumaGrid::diff(&last, &curr, luma::DEFAULT_THRESHOLD);
        if since_before.changed_cells > 0 {
            changed_cells = since_before.changed_cells;
        }
        last = curr;
        if poll_idx >= 1 && changed_cells > 0 && step_delta.changed_cells <= 1 {
            break;
        }
    }
    Ok(SettleResult {
        changed_cells,
        polls,
    })
}

fn draw_action_overlay(
    ui: &mut Overlay,
    full: Rect,
    prepared: &Prepared,
    summary: &str,
    last_text: &mut Option<String>,
) {
    let _ = ui.draw(json!({"type": "clear"}));
    let local = |x: i32, y: i32| -> (i64, i64) {
        (
            (i64::from(x) - i64::from(full.x)).clamp(0, i64::from(full.width)),
            (i64::from(y) - i64::from(full.y)).clamp(0, i64::from(full.height)),
        )
    };
    match prepared {
        Prepared::Input(
            Request::Click { x, y, .. }
            | Request::PointerMove { x, y }
            | Request::Scroll { x, y, .. },
        ) => {
            let (lx, ly) = local(*x, *y);
            let rx = (lx - 24).clamp(0, i64::from(full.width.saturating_sub(1)));
            let ry = (ly - 24).clamp(0, i64::from(full.height.saturating_sub(1)));
            let rw = 48i64.min(i64::from(full.width) - rx).max(1);
            let rh = 48i64.min(i64::from(full.height) - ry).max(1);
            let _ = ui.draw(json!({
                "type": "rect",
                "id": "action",
                "x": rx,
                "y": ry,
                "width": rw,
                "height": rh,
            }));
        }
        Prepared::Input(Request::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            ..
        }) => {
            let (sx, sy) = local(*from_x, *from_y);
            let (ex, ey) = local(*to_x, *to_y);
            let _ = ui.draw(json!({
                "type": "arrow",
                "id": "action",
                "x": sx,
                "y": sy,
                "end_x": ex,
                "end_y": ey,
            }));
        }
        _ => {}
    }
    let label_text = if summary.trim().is_empty() {
        prepared.summary()
    } else {
        summary.trim().to_owned()
    };
    let _ = overlay::present(
        Some(ui),
        json!({"type": "label", "id": "summary", "text": label_text}),
        "Live",
        last_text,
        &mut std::io::stderr(),
    );
}

fn run_watch(
    source: &Source<'_>,
    worker: &mut Worker,
    condition: &str,
    ctl: Option<&Control>,
    mut overlay: Option<&mut Overlay>,
) -> Result<bool> {
    let mut prev_grid: Option<LumaGrid> = None;
    let questions = [Question {
        name: "condition_met".into(),
        kind: "predicate".into(),
        instructions: condition.to_owned(),
        choices: Vec::new(),
    }];
    let context = format!("Watch condition: {condition}");
    loop {
        if let Some(c) = ctl {
            if c.stopped() {
                return Ok(false);
            }
            let (_, paused) = c.snapshot();
            if paused {
                if let Some(ui) = overlay.as_deref_mut() {
                    let _ = ui.status(true, false);
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        }
        let frame = source.grab(source.full)?;
        let curr_grid = LumaGrid::from_jpeg(&frame.jpeg)?;
        if let Some(prev) = &prev_grid {
            if LumaGrid::diff(prev, &curr_grid, luma::DEFAULT_THRESHOLD).changed_cells == 0 {
                std::thread::sleep(WATCH_POLL_INTERVAL);
                continue;
            }
        }
        prev_grid = Some(curr_grid);
        let res = worker.decide(&context, Some(&frame.jpeg), &questions)?;
        let prob = res
            .answers
            .get("condition_met")
            .and_then(|a| a.probability)
            .unwrap_or(0.0);
        eprintln!("Watch condition_met: p={prob:.2}");
        if prob >= WATCH_THRESHOLD {
            println!("Watch condition met (p={prob:.2}): {condition}");
            return Ok(true);
        }
        if source.is_static_file() {
            bail!("watch condition not met on static image (p={prob:.2})");
        }
        std::thread::sleep(WATCH_POLL_INTERVAL);
    }
}

pub(crate) fn run(client: &Client, private_dir: Option<&Path>, opts: &Options) -> Result<()> {
    if private_dir.is_some() {
        ensure!(
            opts.overlay.is_none(),
            "--overlay requires a physical GNOME display, not --private"
        );
        ensure!(
            !opts.takeover,
            "--takeover is only supported on physical seat0, not --private"
        );
    }
    if opts.overlay.is_some() {
        ensure!(opts.display.is_some(), "--overlay requires --display");
    }
    if opts.takeover {
        ensure!(opts.display.is_some(), "--takeover requires --display");
    }

    let providers_cfg = LoadedConfig::load(opts.config.as_deref())?;
    let mut prompt = if opts.watch_only {
        opts.prompt.clone().unwrap_or_default()
    } else {
        opts.prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("supply a goal")?
            .to_owned()
    };

    let planner = if opts.watch_only {
        None
    } else {
        Some(providers_cfg.resolve_planner(
            opts.provider.as_deref(),
            opts.model.as_deref(),
            opts.endpoint.as_deref(),
        )?)
    };
    if opts.lookback.is_some() {
        let p = planner
            .as_ref()
            .context("--lookback requires a planner session")?;
        ensure!(
            p.api == "responses" && p.model == "gpt-6.3-astra",
            "--lookback requires --provider responses --model gpt-6.3-astra"
        );
    }
    let want_decider = opts.decider.is_some()
        || opts.decider_model.is_some()
        || opts.decider_endpoint.is_some()
        || opts.watch.is_some();
    let decider = if want_decider {
        Some(providers_cfg.resolve_decider(
            opts.decider.as_deref(),
            opts.decider_model.as_deref(),
            opts.decider_endpoint.as_deref(),
        )?)
    } else {
        None
    };

    let source = Source::open(client, private_dir, opts)?;
    let worker_cfg = WorkerConfig {
        worker: opts.worker.clone(),
        provider: planner.as_ref().map(|p| p.api.clone()),
        model: planner.as_ref().map(|p| p.model.clone()),
        endpoint: planner.as_ref().and_then(|p| p.endpoint.clone()),
        api_key: planner.as_ref().and_then(|p| p.api_key.clone()),
        decider_provider: decider.as_ref().map(|d| d.decision_api.clone()),
        decider_model: decider.as_ref().and_then(|d| d.model.clone()),
        decider_endpoint: decider.as_ref().and_then(|d| d.endpoint.clone()),
        decision_api_key: decider.as_ref().and_then(|d| d.api_key.clone()),
    };
    let mut worker = Worker::start(&worker_cfg)?;

    let need_ctl = opts.interactive || opts.takeover || opts.overlay.is_some();
    let ctl = if need_ctl {
        let physical = if opts.takeover && private_dir.is_none() {
            Some(client.clone())
        } else {
            None
        };
        let c = Control::new(Weak::new(), physical, opts.execute)?;
        if opts.interactive {
            c.interactive();
        }
        Some(c)
    } else {
        None
    };

    let mut overlay = opts
        .overlay
        .map(|mode| {
            let display = opts
                .display
                .as_deref()
                .context("--overlay requires --display")?;
            let mut ui = Overlay::start(
                mode,
                display,
                (source.full.width, source.full.height),
                ctl.clone().expect("control initialized for overlay"),
                None,
            )?;
            ui.status(false, opts.execute)?;
            Ok::<_, anyhow::Error>(ui)
        })
        .transpose()?;

    if let Some(condition) = &opts.watch {
        let triggered = run_watch(&source, &mut worker, condition, ctl.as_ref(), overlay.as_mut())?;
        if !triggered || opts.watch_only {
            return Ok(());
        }
    }

    let runtime = (!source.is_static_file() && source.private_desktop().is_none())
        .then(Runtime::new)
        .transpose()?;
    let hand = if source.private_desktop().is_some() {
        Some(handedness::Handedness::normal("private sway desktop"))
    } else if opts.execute {
        runtime
            .as_ref()
            .map(|rt| rt.block_on(handedness::detect()))
    } else {
        None
    };

    let mut history = Vec::new();
    let mut region = source.full;
    let mut unchanged_streak = 0u32;
    let mut verifier_overrides = 0u32;
    let mut last_overlay_text = None;

    for step in 1..=opts.max_steps {
        let mut epoch = 0u64;
        if let Some(c) = &ctl {
            loop {
                if c.stopped() {
                    return Ok(());
                }
                let (gen, paused) = c.snapshot();
                if paused {
                    if let Some(ui) = &mut overlay {
                        let _ = ui.status(true, false);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                if let Some(Some(followup)) = c.take_prompt(gen) {
                    if !followup.is_empty() {
                        prompt = followup;
                        region = source.full;
                        unchanged_streak = 0;
                        verifier_overrides = 0;
                        history.push(json!({
                            "seq": step,
                            "action_id": format!("user-{step}"),
                            "action_kind": "user_followup",
                            "summary": format!("User updated instruction: {prompt}"),
                            "outcome": "updated",
                            "verified": true,
                        }));
                    }
                }
                if let Some(ui) = &mut overlay {
                    let _ = ui.status(false, opts.execute);
                }
                epoch = gen;
                break;
            }
        }

        let frame = source.grab(region)?;
        let before_grid = opts
            .execute
            .then(|| LumaGrid::from_jpeg(&frame.jpeg))
            .transpose()?;
        let focus_text = collect_focus(&source, runtime.as_ref());
        let d = worker.plan(&prompt, step, &frame, &history, focus_text.as_deref())?;
        source.check()?;

        if let Some(c) = &ctl {
            if c.stopped() {
                return Ok(());
            }
            if c.cancelled(epoch) {
                continue;
            }
        }

        if d.observe {
            ensure!(
                frame.clip.is_some(),
                "observation requests require a live lookback window"
            );
            println!("Watching  {:?}", d.summary);
            history.push(json!({
                "seq": step,
                "action_id": step.to_string(),
                "action_kind": "observe",
                "summary": d.summary,
                "outcome": "observed",
                "verified": false
            }));
            if step < opts.max_steps {
                std::thread::sleep(Duration::from_secs(1));
            }
            continue;
        }

        if d.done {
            if opts.execute && decider.is_some() && verifier_overrides < MAX_VERIFIER_OVERRIDES {
                let latest = source.grab(source.full)?;
                let q = [Question {
                    name: "goal_completed".into(),
                    kind: "predicate".into(),
                    instructions: format!(
                        "Has the user's goal been completely achieved in the current screenshot? Goal: {prompt}"
                    ),
                    choices: Vec::new(),
                }];
                let ctx = format!("Goal: {prompt}\nPlanner claimed completion: {}", d.summary);
                let res = worker.decide(&ctx, Some(&latest.jpeg), &q)?;
                let prob = res
                    .answers
                    .get("goal_completed")
                    .and_then(|a| a.probability)
                    .unwrap_or(0.0);
                if prob < DONE_VERIFY_THRESHOLD {
                    verifier_overrides += 1;
                    eprintln!(
                        "Verifier rejected premature completion (p={prob:.2}, override {verifier_overrides}/{MAX_VERIFIER_OVERRIDES})"
                    );
                    history.push(json!({
                        "seq": step,
                        "action_id": step.to_string(),
                        "action_kind": "verify_done",
                        "summary": format!(
                            "Verifier rejected premature completion (goal_completed probability={prob:.2}). The goal does not appear complete on screen yet; continue working."
                        ),
                        "outcome": "done_rejected",
                        "verified": false
                    }));
                    region = source.full;
                    continue;
                }
            }
            if let Some(ui) = &mut overlay {
                let _ = overlay::present(
                    Some(ui),
                    json!({"type": "clear"}),
                    "Live",
                    &mut last_overlay_text,
                    &mut std::io::stderr(),
                );
            }
            println!("Planner reports completion  {:?}", d.summary);
            return Ok(());
        }

        if d.refused {
            bail!("planner refused  {:?}", d.summary);
        }

        if !d.clarify_question.is_empty() {
            println!("Planner asks  {:?}", d.clarify_question);
            return Ok(());
        }

        if let Some(crop) = d.inspect_roi {
            let next = crop.resolve(&frame.info)?;
            ensure!(next != region, "planner asked to inspect the same region");
            region = next;
            history.push(json!({
                "seq": step,
                "action_id": step.to_string(),
                "action_kind": "inspect_roi",
                "summary": "The next image is a crop. Use its own pixel coordinates.",
                "outcome": "cropped",
                "verified": true
            }));
            continue;
        }

        let action = d.action.context("planner returned no action")?;
        let prepared = action.prepare(&frame.info)?;
        if !opts.execute {
            println!("Suggested gesture  {}", prepared.summary());
            if !d.summary.is_empty() {
                println!("Planner  {:?}", d.summary);
            }
            return Ok(());
        }

        let hand = hand.as_ref().context("missing pointer handedness")?;
        if let Some(ui) = &mut overlay {
            draw_action_overlay(ui, source.full, &prepared, &d.summary, &mut last_overlay_text);
        }

        if let Some(priv_desk) = source.private_desktop() {
            dispatch(priv_desk, hand, prepared)?;
        } else {
            let guarded = PhysicalGuarded {
                client,
                session: source.session.as_deref().context("no desktop session")?,
                revision: source.revision,
            };
            dispatch(&guarded, hand, prepared)?;
        }

        let before = before_grid.as_ref().expect("before_grid captured when execute=true");
        let settled = settle_after_action(
            before,
            || LumaGrid::from_jpeg(&source.grab(region)?.jpeg),
            || std::thread::sleep(SETTLE_INTERVAL),
            || ctl.as_ref().is_some_and(|c| c.stopped()),
        )?;

        if settled.changed_cells == 0 {
            unchanged_streak += 1;
            let summary = if unchanged_streak >= 2 {
                format!(
                    "{} (Note: screen unchanged for {unchanged_streak} consecutive steps; try a different target, click to focus first, or use another approach.)",
                    d.summary
                )
            } else {
                d.summary
            };
            history.push(json!({
                "seq": step,
                "action_id": step.to_string(),
                "action_kind": action.kind,
                "summary": summary,
                "outcome": "submitted_screen_unchanged",
                "verified": false
            }));
        } else {
            unchanged_streak = 0;
            history.push(json!({
                "seq": step,
                "action_id": step.to_string(),
                "action_kind": action.kind,
                "summary": d.summary,
                "outcome": "submitted",
                "verified": false
            }));
        }
        region = source.full;
    }

    bail!("reached the limit of {} planner calls", opts.max_steps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn solid(luma: u8) -> LumaGrid {
        LumaGrid::from_rgba(&RgbaImage::from_pixel(640, 360, Rgba([luma, luma, luma, 255])))
    }

    #[test]
    fn settle_exits_early_once_change_stabilizes() -> Result<()> {
        let before = solid(20);
        let changed = solid(200);
        let frames = [changed.clone(), changed.clone(), changed.clone()];
        let mut idx = 0;
        let res = settle_after_action(
            &before,
            || {
                let g = frames[idx].clone();
                idx += 1;
                Ok(g)
            },
            || {},
            || false,
        )?;
        assert!(res.changed_cells > 0);
        assert_eq!(res.polls, 2);
        Ok(())
    }

    #[test]
    fn settle_reports_unchanged_without_bailing() -> Result<()> {
        let before = solid(40);
        let res = settle_after_action(&before, || Ok(before.clone()), || {}, || false)?;
        assert_eq!(res.changed_cells, 0);
        assert_eq!(res.polls, SETTLE_POLLS);
        Ok(())
    }
}
