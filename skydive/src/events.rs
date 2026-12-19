//! This preview has no input channel to the desktop. Never let the peer
//! mistake a printed suggestion for a completed gesture.
use std::collections::HashSet;

use anyhow::{Result, bail, ensure};
use opendyv_protocol::{
    ClientEvent, CloseReason, CommandExecutionResult, CommandKind, CommandUpdateOp, SafetyOutcome,
    ServerEvent,
};

#[derive(Default)]
pub struct Preview {
    closed_ids: HashSet<String>,
    pub label: Option<String>,
    pub finished: bool,
    pub ready: usize,
}

impl Preview {
    fn show(&mut self, label: Option<String>) {
        if let Some(text) = label.filter(|t| !t.trim().is_empty()) {
            eprintln!("Skydive  {text:?}");
            self.label = Some(text.chars().take(1024).collect());
        }
    }
    pub fn handle(&mut self, event: ServerEvent) -> Result<Option<ClientEvent>> {
        match event {
            ServerEvent::ComputerCommands { updates, .. } => {
                let mut results = vec![];
                // An invalidated command stays invalid even if replayed as ready.
                for update in &updates {
                    if update.op == CommandUpdateOp::Cancelled {
                        self.closed_ids.insert(update.id.clone());
                    }
                }
                for update in updates {
                    if update.op != CommandUpdateOp::Ready {
                        continue;
                    }
                    ensure!(
                        !update.id.is_empty() && update.id.len() <= 256,
                        "invalid command ID"
                    );
                    if !self.closed_ids.insert(update.id.clone()) {
                        return Ok(Some(ClientEvent::input_nack("stale_command")));
                    }
                    let Some(cmd) = update.command else {
                        bail!("missing complete command")
                    };
                    self.ready += 1;
                    // Debug-format all remote strings to escape terminal controls.
                    match cmd.kind {
                        CommandKind::Label => self.show(cmd.text.or(cmd.title)),
                        CommandKind::Stop | CommandKind::Hangup | CommandKind::TaskFinish => {
                            self.show(cmd.text.or(cmd.title));
                            self.finished = true;
                        }
                        kind => {
                            let coords = cmd.at.map(|p| (p.x, p.y)).or(cmd.x.zip(cmd.y));
                            eprintln!("Preview only  {kind:?}  video coordinates {coords:?}");
                        }
                    }
                    results.push(CommandExecutionResult {
                        command_id: update.id,
                        ok: false,
                        error: Some("preview_only".into()),
                        output: None,
                        timing: None,
                    });
                }
                ensure!(self.closed_ids.len() <= 4096, "too many commands");
                if !results.is_empty() {
                    let reply = ClientEvent::command_results(results);
                    if reply.to_wire_bytes().is_err() {
                        return Ok(Some(ClientEvent::input_nack("preview_only")));
                    }
                    return Ok(Some(reply));
                }
            }
            ServerEvent::ComputerLabelUpdated {
                title: Some(text), ..
            } => self.show(Some(text)),
            ServerEvent::InputAccepted { .. } => eprintln!("Skydive accepted the prompt"),
            ServerEvent::SessionClosed { reason, .. } => {
                if matches!(
                    reason,
                    Some(CloseReason::ProtocolError | CloseReason::Expired)
                ) {
                    bail!("Skydive ended the session ({reason:?})")
                }
                eprintln!("Skydive closed the session  {reason:?}");
                self.finished = true;
            }
            ServerEvent::ComputerSafetyFinished { outcome, .. }
                if outcome != SafetyOutcome::Allowed =>
            {
                bail!("safety check ended the preview ({outcome:?})")
            }
            ServerEvent::Error { code, message } => {
                return Err(crate::signaling::service_error(code, message));
            }
            ServerEvent::ToolCall { .. } => bail!("tool requests are disabled in preview"),
            _ => {}
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn batch(op: &str) -> ServerEvent {
        serde_json::from_value(
            json!({"type":"computer.commands","updates":[{"command_id":"a","op":op,
            "command":{"type":"computer.click","x":15,"y":20}}]}),
        )
        .unwrap()
    }

    #[test]
    fn empty_finish_preserves_last_label() -> Result<()> {
        let mut p = Preview::default();
        let event = |kind: &str, id: &str, text: &str| {
            serde_json::from_value(json!({
                "type":"computer.commands","updates":[{"command_id":id,"op":"ready",
                "command":{"type":kind,"text":text}}]
            }))
            .unwrap()
        };
        p.handle(event("computer.label", "first", "A blue square"))?;
        p.handle(event("computer.stop", "last", ""))?;
        assert_eq!(p.label.as_deref(), Some("A blue square"));
        assert!(p.finished);
        Ok(())
    }

    #[test]
    fn ready_is_refused_and_never_executed_twice() -> Result<()> {
        let mut p = Preview::default();
        assert!(p.handle(batch("begin"))?.is_none());
        let reply = p.handle(batch("ready"))?.unwrap();
        let wire = serde_json::to_value(reply)?;
        assert_eq!(wire["results"][0]["status"], "failed");
        assert!(matches!(
            p.handle(batch("ready"))?,
            Some(ClientEvent::ComputerInputNack { .. })
        ));
        assert_eq!(p.ready, 1);
        Ok(())
    }
    #[test]
    fn cancellation_invalidates_a_late_ready() -> Result<()> {
        let mut p = Preview::default();
        p.handle(batch("cancelled"))?;
        assert!(matches!(
            p.handle(batch("ready"))?,
            Some(ClientEvent::ComputerInputNack { .. })
        ));
        assert_eq!(p.ready, 0);
        Ok(())
    }
}
