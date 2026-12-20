//! One child per task, one request in flight. Only the child contacts the
//! selected endpoint. Neither the model nor its output chooses a command.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdout, Command, Stdio},
};

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use kmscua_mcp::libexec;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{action::Action, frame::Crop};

const PROXY_ENV_VARS: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "NO_PROXY",
    "no_proxy",
];

pub(crate) struct WorkerConfig {
    pub worker: Option<PathBuf>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub endpoint: Option<String>,
    pub api_key: Option<OsString>,
    pub decider_provider: Option<String>,
    pub decider_model: Option<String>,
    pub decider_endpoint: Option<String>,
    pub decision_api_key: Option<OsString>,
}

pub(crate) struct Worker {
    process: Child,
    replies: BufReader<ChildStdout>,
    task: String,
    decide_seq: u64,
}

#[derive(Deserialize)]
struct PlanReply {
    id: String,
    decision: Option<Decision>,
    error: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Decision {
    #[serde(default)]
    pub observe: bool,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub clarify_question: String,
    #[serde(default)]
    pub refused: bool,
    pub inspect_roi: Option<Crop>,
    pub action: Option<Action>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ChoiceOption {
    pub value: String,
    pub description: String,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Question {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub instructions: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<ChoiceOption>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Answer {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probability: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probabilities: Option<BTreeMap<String, f64>>,
    pub confidence: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct DecideResult {
    pub latency_ms: f64,
    pub answers: BTreeMap<String, Answer>,
}

#[derive(Deserialize)]
struct DecideReply {
    id: String,
    #[serde(default)]
    latency_ms: f64,
    answers: Option<BTreeMap<String, Answer>>,
    error: Option<String>,
}

fn build_worker_command(
    path: &std::path::Path,
    cfg: &WorkerConfig,
    proxy_lookup: &impl Fn(&str) -> Option<OsString>,
) -> Command {
    let mut cmd = Command::new(path);
    cmd.env_clear();
    for &name in PROXY_ENV_VARS {
        if let Some(value) = proxy_lookup(name) {
            cmd.env(name, value);
        }
    }
    if cfg.model.as_deref().is_some_and(|m| !m.is_empty()) {
        if let Some(key) = cfg.api_key.as_ref().filter(|v| !v.is_empty()) {
            cmd.env("KMSCUA_API_KEY", key);
        }
    }
    if cfg
        .decider_provider
        .as_deref()
        .is_some_and(|p| !p.is_empty())
    {
        if let Some(key) = cfg.decision_api_key.as_ref().filter(|v| !v.is_empty()) {
            cmd.env("KMSCUA_DECISION_API_KEY", key);
        }
    }

    if let Some(provider) = cfg.provider.as_deref().filter(|s| !s.is_empty()) {
        cmd.args(["--provider", provider]);
    }
    if let Some(model) = cfg.model.as_deref().filter(|s| !s.is_empty()) {
        cmd.args(["--model", model]);
    }
    if let Some(endpoint) = cfg.endpoint.as_deref().filter(|s| !s.is_empty()) {
        cmd.args(["--endpoint", endpoint]);
    }
    if let Some(dp) = cfg.decider_provider.as_deref().filter(|s| !s.is_empty()) {
        cmd.args(["--decider-provider", dp]);
    }
    if let Some(dm) = cfg.decider_model.as_deref().filter(|s| !s.is_empty()) {
        cmd.args(["--decider-model", dm]);
    }
    if let Some(de) = cfg.decider_endpoint.as_deref().filter(|s| !s.is_empty()) {
        cmd.args(["--decider-endpoint", de]);
    }
    cmd
}

impl Worker {
    pub fn start(cfg: &WorkerConfig) -> Result<Self> {
        let path = match &cfg.worker {
            Some(p) => p.clone(),
            None => libexec::resolve_helper("cua-planner")?,
        };
        let mut cmd = build_worker_command(&path, cfg, &|name| std::env::var_os(name));
        let mut process = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .with_context(|| {
                format!(
                    "start {} (build worker/ or specify --worker)",
                    path.display()
                )
            })?;
        let replies = BufReader::new(process.stdout.take().unwrap());
        let task = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        Ok(Self {
            process,
            replies,
            task,
            decide_seq: 0,
        })
    }

    fn exchange_line(&mut self, request: &Value) -> Result<Vec<u8>> {
        let input = self
            .process
            .stdin
            .as_mut()
            .context("missing planner input")?;
        serde_json::to_writer(&mut *input, request)?;
        input.write_all(b"\n")?;
        input.flush()?;
        let mut bytes = Vec::new();
        self.replies
            .by_ref()
            .take(1024 * 1024)
            .read_until(b'\n', &mut bytes)?;
        ensure!(
            bytes.last() == Some(&b'\n'),
            "planner closed or returned an oversized reply"
        );
        Ok(bytes)
    }

    pub fn plan(
        &mut self,
        prompt: &str,
        step: u32,
        frame: &super::frame::Frame,
        history: &[Value],
        focus: Option<&str>,
    ) -> Result<Decision> {
        let id = format!("{}-{step}", self.task);
        let mut request = json!({
            "kind": "plan",
            "task_id": self.task,
            "id": id,
            "prompt": prompt,
            "step": step,
            "history": history,
            "jpeg": STANDARD.encode(&frame.jpeg),
            "clip": frame.clip,
        });
        if let Some(focus) = focus.map(str::trim).filter(|s| !s.is_empty()) {
            request["focus"] = json!(focus);
        }
        let bytes = self.exchange_line(&request)?;
        let reply: PlanReply = serde_json::from_slice(&bytes).context("invalid planner reply")?;
        ensure!(
            reply.id == id,
            "discarded reply for a different observation"
        );
        if let Some(e) = reply.error {
            bail!("planner error: {e:?}");
        }
        let d = reply.decision.context("missing decision")?;
        ensure!(
            [
                d.observe,
                d.done,
                d.refused,
                !d.clarify_question.is_empty(),
                d.inspect_roi.is_some(),
                d.action.is_some()
            ]
            .into_iter()
            .filter(|v| *v)
            .count()
                == 1,
            "ambiguous decision"
        );
        Ok(d)
    }

    pub fn decide(
        &mut self,
        context: &str,
        jpeg: Option<&[u8]>,
        questions: &[Question],
    ) -> Result<DecideResult> {
        ensure!(
            (1..=16).contains(&questions.len()),
            "decide requires 1..=16 questions"
        );
        self.decide_seq += 1;
        let id = format!("{}-d-{}", self.task, self.decide_seq);
        let mut request = json!({
            "kind": "decide",
            "id": id,
            "context": context,
            "questions": questions,
        });
        if let Some(bytes) = jpeg {
            request["jpeg"] = json!(STANDARD.encode(bytes));
        }
        let bytes = self.exchange_line(&request)?;
        let reply: DecideReply =
            serde_json::from_slice(&bytes).context("invalid decider reply")?;
        ensure!(reply.id == id, "discarded decider reply for a different id");
        if let Some(e) = reply.error {
            bail!("decider error: {e:?}");
        }
        let answers = reply.answers.context("missing decider answers")?;
        for q in questions {
            let ans = answers
                .get(&q.name)
                .with_context(|| format!("missing answer for question {:?}", q.name))?;
            ensure!(
                ans.confidence.is_finite() && (0.0..=1.0).contains(&ans.confidence),
                "invalid confidence for {:?}",
                q.name
            );
            if q.kind == "predicate" {
                let p = ans
                    .probability
                    .with_context(|| format!("missing probability for {:?}", q.name))?;
                ensure!(
                    p.is_finite() && (0.0..=1.0).contains(&p),
                    "invalid probability for {:?}",
                    q.name
                );
            } else if q.kind == "choice" {
                let choice = ans
                    .choice
                    .as_deref()
                    .filter(|c| !c.is_empty())
                    .with_context(|| format!("missing choice for {:?}", q.name))?;
                ensure!(
                    q.choices.iter().any(|c| c.value == choice),
                    "unexpected choice {choice:?} for {:?}",
                    q.name
                );
            }
        }
        Ok(DecideResult {
            latency_ms: reply.latency_ms,
            answers,
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.process.stdin.take();
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::path::Path;

    #[test]
    fn worker_command_clears_env_and_passes_only_resolved_keys_and_proxies() {
        let cfg = WorkerConfig {
            worker: None,
            provider: Some("gemini".into()),
            model: Some("gemini-3.8-flash".into()),
            endpoint: None,
            api_key: Some(OsString::from("plan-key")),
            decider_provider: Some("openai".into()),
            decider_model: Some("gpt-6-luna".into()),
            decider_endpoint: None,
            decision_api_key: Some(OsString::from("dec-key")),
        };
        let cmd = build_worker_command(Path::new("/bin/cua-planner"), &cfg, &|k| {
            (k == "HTTPS_PROXY").then(|| OsString::from("http://127.0.0.1:36000"))
        });
        let envs: BTreeMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        assert_eq!(envs.len(), 3);
        assert_eq!(
            envs.get(OsStr::new("HTTPS_PROXY")),
            Some(&Some(OsStr::new("http://127.0.0.1:36000")))
        );
        assert_eq!(
            envs.get(OsStr::new("KMSCUA_API_KEY")),
            Some(&Some(OsStr::new("plan-key")))
        );
        assert_eq!(
            envs.get(OsStr::new("KMSCUA_DECISION_API_KEY")),
            Some(&Some(OsStr::new("dec-key")))
        );
    }
}
