//! One child per task, one request in flight. Only the child contacts the
//! selected endpoint. Neither the model nor its output chooses a command.
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdout, Command, Stdio},
};

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{action::Action, frame::Crop, Options};

pub(super) struct Worker {
    process: Child,
    replies: BufReader<ChildStdout>,
    task: String,
}

#[derive(Deserialize)]
struct Reply {
    id: String,
    decision: Option<Decision>,
    error: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Decision {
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

impl Worker {
    pub fn start(opts: &Options) -> Result<Self> {
        let path = match &opts.worker {
            Some(p) => p.clone(),
            None => std::env::current_exe()?.with_file_name("cua-planner"),
        };
        let mut cmd = Command::new(&path);
        cmd.env_clear();
        for name in [
            "KMSCUA_API_KEY",
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "NO_PROXY",
            "no_proxy",
        ] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        let mut process = cmd
            .args([
                "--provider",
                &opts.provider,
                "--model",
                &opts.model,
                "--endpoint",
                &opts.endpoint,
            ])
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
        })
    }

    pub fn plan(
        &mut self,
        prompt: &str,
        step: u32,
        frame: &super::frame::Frame,
        history: &[Value],
    ) -> Result<Decision> {
        let id = format!("{}-{step}", self.task);
        let input = self
            .process
            .stdin
            .as_mut()
            .context("missing planner input")?;
        let request = json!({"task_id":self.task,"id":id,"prompt":prompt,"step":step,
            "history":history,"jpeg":STANDARD.encode(&frame.jpeg),"clip":frame.clip});
        serde_json::to_writer(&mut *input, &request)?;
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
        let reply: Reply = serde_json::from_slice(&bytes).context("invalid planner reply")?;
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
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.process.stdin.take();
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
