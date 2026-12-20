//! Shared GNOME Shell overlay bridge for `cua live` and `cua skydive`.

use super::control::Control;
use anyhow::{ensure, Context, Result};
use kmscua_mcp::libexec;
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

#[derive(Copy, Clone, Debug, Eq, PartialEq, clap::ValueEnum)]
pub(crate) enum OverlayMode {
    Controls,
    Ink,
}

pub(crate) struct Overlay {
    child: Child,
    input: ChildStdin,
    ack: Receiver<String>,
    mode: OverlayMode,
    closing: Arc<AtomicBool>,
    exit: Option<String>,
}

/// A label has a text representation even on a desktop without a canvas.
/// Report delivery only after the enabled outputs have accepted it.
pub(crate) fn present(
    ui: Option<&mut Overlay>,
    data: Value,
    speaker: &str,
    last_text: &mut Option<String>,
    terminal: &mut impl Write,
) -> Result<bool> {
    let clear = data["type"] == "clear";
    let label = if data["type"] == "label" {
        let text = data["text"].as_str().context("missing label text")?;
        ensure!(
            !text.trim().is_empty() && text.len() <= 4096,
            "invalid label text"
        );
        Some(text.to_owned())
    } else {
        None
    };
    let drawn = match ui {
        Some(overlay) => overlay.draw(data)?,
        None => false,
    };
    if let Some(text) = label {
        // Repeated labels can have different positions or IDs. Still
        // deliver those to Shell, but print the escaped text only once.
        if last_text.as_ref() != Some(&text) {
            writeln!(terminal, "{speaker}  {text:?}")?;
            *last_text = Some(text);
        }
        return Ok(true);
    }
    if clear {
        // Forget visible feedback without erasing the terminal's history.
        *last_text = None;
        return Ok(true);
    }
    Ok(drawn)
}

impl Overlay {
    pub fn start(
        mode: OverlayMode,
        connector: &str,
        size: (u32, u32),
        ctl: Control,
        exit: Option<String>,
    ) -> Result<Self> {
        let path = libexec::resolve_helper("kmscua-overlay")?;
        let mut child = Command::new(&path)
            .arg("--ack")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .with_context(|| {
                format!(
                    "start {} (install kmscua-overlay and enable the GNOME extension)",
                    path.display()
                )
            })?;
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let (tx, ack) = mpsc::sync_channel(1);
        let closing = Arc::new(AtomicBool::new(false));
        let done = closing.clone();
        thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                match line.as_str() {
                    "ready" | "ok" => {
                        if tx.try_send(line).is_err() {
                            break;
                        }
                    }
                    "pause" | "resume" | "stop" => {
                        if let Err(e) = ctl.command(&format!(":{line}")) {
                            eprintln!("Overlay control failed: {e}");
                        }
                    }
                    _ => break,
                }
            }
            if !ctl.stopped() && !done.load(Ordering::Acquire) {
                eprintln!("Overlay closed. Stopping session.");
                ctl.stop();
            }
        });
        let mut this = Self {
            child,
            input,
            ack,
            mode,
            closing,
            exit,
        };
        this.send(
            json!({
                "type": "monitor",
                "connector": connector,
                "width": size.0,
                "height": size.1,
                "controls_only": mode == OverlayMode::Controls
            }),
            "ready",
        )?;
        Ok(this)
    }

    fn send(&mut self, data: Value, expect: &str) -> Result<()> {
        let bytes = serde_json::to_vec(&data)?;
        ensure!(bytes.len() <= 16384, "overlay update too large");
        self.input.write_all(&bytes)?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;
        ensure!(
            self.ack
                .recv_timeout(Duration::from_secs(3))
                .context("overlay acknowledgement missing")?
                == expect,
            "overlay rejected update"
        );
        Ok(())
    }

    pub fn status(&mut self, paused: bool, armed: bool) -> Result<()> {
        let text = if paused {
            "Paused"
        } else if armed {
            "Sharing · Input allowed"
        } else {
            "Sharing · View only"
        };
        let text = match &self.exit {
            Some(alias) => format!("{text} via {alias}"),
            None => text.to_owned(),
        };
        self.send(json!({"type": "clear"}), "ok")?;
        self.send(json!({"type": "status", "paused": paused, "text": text}), "ok")
    }

    pub fn draw(&mut self, data: Value) -> Result<bool> {
        ensure!(
            matches!(
                data["type"].as_str(),
                Some("label" | "rect" | "ink" | "arrow" | "clear")
            ),
            "invalid overlay command"
        );
        if self.mode == OverlayMode::Controls {
            return Ok(false);
        }
        self.send(data, "ok")?;
        Ok(true)
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_delivers_escaped_labels_and_rejects_geometry() -> Result<()> {
        let mut out = vec![];
        let mut last = None;
        let label = json!({"type":"label","x":0,"y":10,"text":"Result\n\u{1b}[31m"});
        assert!(present(None, label.clone(), "Skydive", &mut last, &mut out)?);
        assert!(present(None, label.clone(), "Skydive", &mut last, &mut out)?);
        assert_eq!(
            String::from_utf8(out.clone())?,
            "Skydive  \"Result\\n\\u{1b}[31m\"\n"
        );
        assert!(!present(None, json!({"type":"rect"}), "Skydive", &mut last, &mut out)?);
        assert!(present(None, json!({"type":"clear"}), "Skydive", &mut last, &mut out)?);
        assert!(last.is_none());
        let mut live_out = vec![];
        assert!(present(None, label.clone(), "Live", &mut last, &mut live_out)?);
        assert_eq!(
            String::from_utf8(live_out)?,
            "Live  \"Result\\n\\u{1b}[31m\"\n"
        );
        last = None;
        assert!(present(None, label, "Skydive", &mut last, &mut [0; 1].as_mut_slice()).is_err());
        assert!(last.is_none());
        Ok(())
    }
}
