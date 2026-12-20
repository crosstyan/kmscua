//! Standalone L1 decision CLI (`cua decide`): structured predicate and choice
//! judgments over text or a screenshot via `cua-planner`'s decider backend.

use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::{ensure, Context, Result};
use kmscua_mcp::Backend;
use kmscua_proto::{ImageFormat, Request, Status};

use super::config::LoadedConfig;
use super::frame;
use super::worker::{ChoiceOption, Question, Worker, WorkerConfig};

#[derive(clap::Args, Debug)]
pub(crate) struct Options {
    /// Path to providers.toml (or KMSCUA_CONFIG).
    #[arg(long, env = "KMSCUA_CONFIG", value_name = "PATH")]
    config: Option<PathBuf>,
    /// Capture one display connector by name (from `cua displays`).
    #[arg(long, conflicts_with_all = ["image", "no_image"])]
    display: Option<String>,
    /// Evaluate a PNG or JPEG image file instead of capturing a screen.
    #[arg(long, conflicts_with_all = ["display", "no_image"])]
    image: Option<PathBuf>,
    /// Send a text-only decision request without capturing a screenshot.
    #[arg(long, conflicts_with_all = ["display", "image"])]
    no_image: bool,
    /// Decision provider name (from providers.toml or built-in gemini|openai).
    #[arg(long)]
    provider: Option<String>,
    /// Decision model (or `provider/model` selector; defaults from providers.toml).
    #[arg(long)]
    model: Option<String>,
    /// Override the provider's decision endpoint URL.
    #[arg(long)]
    endpoint: Option<String>,
    /// Trusted planner/decider executable (defaults to resolved cua-planner).
    #[arg(long)]
    worker: Option<PathBuf>,
    /// Context text accompanying the questions.
    #[arg(long, default_value = "")]
    context: String,
    /// Predicate question: `name=instructions` (repeatable).
    #[arg(short = 'q', long = "predicate", value_name = "NAME=INSTRUCTIONS")]
    predicates: Vec<String>,
    /// Choice question: `name:opt1,opt2=instructions` (repeatable).
    #[arg(short = 'c', long = "choice", value_name = "NAME:OPT1,OPT2=INSTRUCTIONS")]
    choices: Vec<String>,
    /// Maximum dimension of the screenshot sent to the decider.
    #[arg(long, default_value_t = 1280, value_parser = clap::value_parser!(u32).range(64..=4096))]
    max_side: u32,
    /// Print the raw JSON result.
    #[arg(long)]
    json: bool,
}

impl Options {
    pub(crate) fn needs_backend(&self) -> bool {
        !self.no_image && self.image.is_none()
    }
}

fn parse_predicate(raw: &str) -> Result<Question> {
    let (name, instructions) = raw
        .split_once('=')
        .with_context(|| format!("predicate {raw:?} must have format NAME=INSTRUCTIONS"))?;
    let name = name.trim();
    let instructions = instructions.trim();
    ensure!(!name.is_empty(), "predicate name cannot be empty");
    ensure!(
        !instructions.is_empty(),
        "predicate {name:?} instructions cannot be empty"
    );
    Ok(Question {
        name: name.to_owned(),
        kind: "predicate".into(),
        instructions: instructions.to_owned(),
        choices: Vec::new(),
    })
}

fn parse_choice(raw: &str) -> Result<Question> {
    let (head, instructions) = raw.split_once('=').with_context(|| {
        format!("choice {raw:?} must have format NAME:OPT1,OPT2=INSTRUCTIONS")
    })?;
    let (name, opts) = head.split_once(':').with_context(|| {
        format!("choice {raw:?} must have format NAME:OPT1,OPT2=INSTRUCTIONS")
    })?;
    let name = name.trim();
    let instructions = instructions.trim();
    ensure!(!name.is_empty(), "choice name cannot be empty");
    ensure!(
        !instructions.is_empty(),
        "choice {name:?} instructions cannot be empty"
    );
    let mut seen = HashSet::new();
    let mut choices = Vec::new();
    for item in opts.split(',') {
        let value = item.trim();
        ensure!(!value.is_empty(), "empty choice option in {name:?}");
        ensure!(
            seen.insert(value.to_owned()),
            "duplicate choice option {value:?} in {name:?}"
        );
        choices.push(ChoiceOption {
            value: value.to_owned(),
            description: value.to_owned(),
        });
    }
    ensure!(
        (2..=32).contains(&choices.len()),
        "choice {name:?} requires 2..=32 options, got {}",
        choices.len()
    );
    Ok(Question {
        name: name.to_owned(),
        kind: "choice".into(),
        instructions: instructions.to_owned(),
        choices,
    })
}

fn parse_questions(predicates: &[String], choices: &[String]) -> Result<Vec<Question>> {
    let mut questions = Vec::with_capacity(predicates.len() + choices.len());
    let mut names = HashSet::new();
    for raw in predicates {
        let q = parse_predicate(raw)?;
        ensure!(
            names.insert(q.name.clone()),
            "duplicate question name {:?}",
            q.name
        );
        questions.push(q);
    }
    for raw in choices {
        let q = parse_choice(raw)?;
        ensure!(
            names.insert(q.name.clone()),
            "duplicate question name {:?}",
            q.name
        );
        questions.push(q);
    }
    ensure!(
        (1..=16).contains(&questions.len()),
        "supply 1..=16 questions using -q NAME=INSTRUCTIONS or -c NAME:OPT1,OPT2=INSTRUCTIONS"
    );
    Ok(questions)
}

fn capture_image(backend: Option<&dyn Backend>, opts: &Options) -> Result<Option<Vec<u8>>> {
    if opts.no_image {
        return Ok(None);
    }
    if let Some(path) = &opts.image {
        let img = image::open(path).with_context(|| format!("open image {}", path.display()))?;
        return Ok(Some(frame::encode_jpeg(&img, opts.max_side)?));
    }
    let backend = backend.context("no desktop backend available for screenshot")?;
    let region = if let Some(name) = &opts.display {
        let status: Status = backend.call(&Request::Status)?.data()?;
        let rect = status
            .displays
            .iter()
            .find(|d| d.active && d.name == *name)
            .and_then(|d| d.desktop)
            .with_context(|| format!("display {name:?} is inactive or unplaced"))?;
        Some(rect)
    } else {
        None
    };
    let reply = backend.call(&Request::Screenshot {
        max_side: Some(opts.max_side),
        format: ImageFormat::Jpeg,
        quality: Some(85),
        cursor: Some(false),
        region,
    })?;
    Ok(Some(reply.payload))
}

pub(crate) fn run(backend: Option<&dyn Backend>, opts: &Options) -> Result<()> {
    let questions = parse_questions(&opts.predicates, &opts.choices)?;
    let providers_cfg = LoadedConfig::load(opts.config.as_deref())?;
    let resolved = providers_cfg.resolve_decider(
        opts.provider.as_deref(),
        opts.model.as_deref(),
        opts.endpoint.as_deref(),
    )?;

    let jpeg = capture_image(backend, opts)?;
    let context = if opts.context.trim().is_empty() {
        ensure!(
            jpeg.is_some(),
            "--context is required when --no-image is set"
        );
        "Evaluate the questions based on the provided screenshot."
    } else {
        opts.context.trim()
    };

    let cfg = WorkerConfig {
        worker: opts.worker.clone(),
        provider: None,
        model: None,
        endpoint: None,
        api_key: None,
        decider_provider: Some(resolved.decision_api),
        decider_model: resolved.model,
        decider_endpoint: resolved.endpoint,
        decision_api_key: resolved.api_key,
    };
    let mut worker = Worker::start(&cfg)?;
    let result = worker.decide(context, jpeg.as_deref(), &questions)?;

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        for q in &questions {
            if let Some(ans) = result.answers.get(&q.name) {
                if ans.kind == "predicate" {
                    println!(
                        "{}: p={:.3} (confidence={:.3})",
                        q.name,
                        ans.probability.unwrap_or(0.0),
                        ans.confidence
                    );
                } else {
                    let probs = ans
                        .probabilities
                        .as_ref()
                        .map(|m| {
                            m.iter()
                                .map(|(k, v)| format!("{k}={v:.3}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    if probs.is_empty() {
                        println!(
                            "{}: choice={} (confidence={:.3})",
                            q.name,
                            ans.choice.as_deref().unwrap_or("?"),
                            ans.confidence
                        );
                    } else {
                        println!(
                            "{}: choice={} (confidence={:.3}) [{probs}]",
                            q.name,
                            ans.choice.as_deref().unwrap_or("?"),
                            ans.confidence
                        );
                    }
                }
            }
        }
        eprintln!("decider latency: {:.0} ms", result.latency_ms);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_predicates_and_choices() -> Result<()> {
        let qs = parse_questions(
            &["ready=Is the page loaded?".into()],
            &["state:idle,loading,error=What is the app state?".into()],
        )?;
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].name, "ready");
        assert_eq!(qs[0].kind, "predicate");
        assert_eq!(qs[0].instructions, "Is the page loaded?");
        assert!(qs[0].choices.is_empty());

        assert_eq!(qs[1].name, "state");
        assert_eq!(qs[1].kind, "choice");
        assert_eq!(qs[1].choices.len(), 3);
        assert_eq!(qs[1].choices[1].value, "loading");
        Ok(())
    }

    #[test]
    fn rejects_invalid_or_duplicate_questions() {
        assert!(parse_questions(&[], &[]).is_err());
        assert!(parse_questions(&["no_equals".into()], &[]).is_err());
        assert!(parse_questions(&["=missing name".into()], &[]).is_err());
        assert!(parse_questions(&["empty=".into()], &[]).is_err());
        assert!(parse_questions(&[], &["onlyone:a=pick one".into()]).is_err());
        assert!(parse_questions(&[], &["dup:a,a=pick one".into()]).is_err());
        assert!(parse_questions(
            &["same=first".into()],
            &["same:a,b=second".into()]
        )
        .is_err());
    }
}
