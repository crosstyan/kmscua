//! Translate complete commands only. A result means local acceptance, so a
//! terminal preview alone must never be reported as a successful gesture.
mod draw;

use std::collections::HashSet;

use anyhow::{Context, Result, bail, ensure};
use opendyv_protocol::{
    ClientEvent, CloseReason, CommandBody, CommandExecutionResult, CommandKind, CommandUpdate,
    CommandUpdateOp, SafetyOutcome, ServerEvent,
};
use serde_json::Value;

#[derive(Default, PartialEq, Debug)]
enum Progress {
    #[default]
    Active,
    TaskEnded,
    Closed,
}

#[derive(Default)]
pub struct Preview {
    closed_ids: HashSet<String>,
    pending_checks: HashSet<Option<String>>,
    pub label: Option<String>,
    progress: Progress,
    interactive: bool,
    pub ready: usize,
}

impl Preview {
    pub fn finished(&self) -> bool {
        self.progress == Progress::Closed
    }

    pub fn take_task_end(&mut self) -> bool {
        if self.progress != Progress::TaskEnded {
            return false;
        }
        self.progress = Progress::Active;
        true
    }

    pub fn new(interactive: bool) -> Self {
        Self {
            interactive,
            ..Default::default()
        }
    }

    fn draw(&mut self, shape: Value, dispatch: &mut impl FnMut(&str, Value) -> bool) -> bool {
        let label = shape["text"].as_str().map(str::to_owned);
        let delivered = serde_json::to_vec(&shape).is_ok_and(|line| line.len() <= 16_384)
            && dispatch("draw", shape);
        // A stale or paused update must not become a post-session notification.
        if delivered && label.is_some() {
            self.label = label;
        }
        delivered
    }

    #[cfg(test)]
    pub fn handle(&mut self, event: ServerEvent) -> Result<Option<ClientEvent>> {
        self.handle_with(event, |_, _| false)
    }

    pub fn handle_with(
        &mut self,
        event: ServerEvent,
        mut dispatch: impl FnMut(&str, Value) -> bool,
    ) -> Result<Option<ClientEvent>> {
        ensure!(!self.finished(), "Skydive session already ended");
        let result = self.process(event, &mut dispatch);
        if result.is_err() { self.progress = Progress::Closed; }
        result
    }

    fn process(
        &mut self,
        event: ServerEvent,
        dispatch: &mut impl FnMut(&str, Value) -> bool,
    ) -> Result<Option<ClientEvent>> {
        match event {
            ServerEvent::ComputerCommands { updates, .. } => {
                return self.commands(updates, dispatch);
            }
            ServerEvent::ComputerLabelUpdated {
                label_id,
                title: Some(text),
            } if self.pending_checks.is_empty() => {
                if let Some(shape) = draw::label(&text, None, label_id.as_deref()) {
                    self.draw(shape, dispatch);
                }
            }
            ServerEvent::SessionClosed { reason, .. } => {
                if matches!(
                    reason,
                    Some(CloseReason::ProtocolError | CloseReason::Expired)
                ) {
                    bail!("Skydive ended the session ({reason:?})")
                }
                eprintln!("Skydive closed the session  {reason:?}");
                self.progress = Progress::Closed;
            }
            ServerEvent::ComputerSafetyStarted { check_id } => {
                ensure!(
                    check_id.as_ref().is_none_or(|id| id.len() <= 256)
                        && self.pending_checks.len() < 4096
                        && self.pending_checks.insert(check_id),
                    "invalid or duplicate safety check"
                );
            }
            ServerEvent::ComputerSafetyFinished {
                check_id, outcome, ..
            } => {
                ensure!(
                    outcome == SafetyOutcome::Allowed,
                    "safety check ended the preview ({outcome:?})"
                );
                ensure!(
                    self.pending_checks.is_empty() || self.pending_checks.remove(&check_id),
                    "unexpected safety check completion"
                );
            }
            ServerEvent::Error { code, message } => {
                return Err(crate::signaling::service_error(code, message));
            }
            ServerEvent::ToolCall { .. } => bail!("tool requests are disabled in preview"),
            ServerEvent::Unknown => bail!("unrecognized Skydive event"),
            _ => {}
        }
        Ok(None)
    }

    fn commands(
        &mut self,
        updates: Vec<CommandUpdate>,
        dispatch: &mut impl FnMut(&str, Value) -> bool,
    ) -> Result<Option<ClientEvent>> {
        // Validate the entire batch first. A cancellation can follow its ready
        // in the same message. Even rejected IDs must never become actionable.
        for update in &updates {
            if matches!(
                update.op,
                CommandUpdateOp::Ready | CommandUpdateOp::Cancelled
            ) {
                ensure!((1..=256).contains(&update.id.len()), "invalid command ID");
            }
            if update.op == CommandUpdateOp::Cancelled {
                self.closed_ids.insert(update.id.clone());
            }
        }
        let mut stale = false;
        let mut commands = vec![];
        let mut results = vec![];
        for update in updates {
            if update.op != CommandUpdateOp::Ready {
                continue;
            }
            stale |= !self.closed_ids.insert(update.id.clone());
            commands.push(update.command.context("missing complete command")?);
            results.push(CommandExecutionResult {
                command_id: update.id,
                ok: false,
                // Size the largest possible reply before allowing any action.
                error: Some("skipped_after_task_finish".into()),
                output: None,
                timing: None,
            });
        }
        ensure!(self.closed_ids.len() <= 4096, "too many commands");
        if stale {
            return Ok(Some(ClientEvent::input_nack("stale_command")));
        }
        if results.is_empty() {
            return Ok(None);
        }
        let mut reply = ClientEvent::command_results(results);
        if reply.to_wire_bytes().is_err() {
            return Ok(Some(ClientEvent::input_nack("results_too_large")));
        }
        let ClientEvent::ComputerCommandResults { results, .. } = &mut reply else {
            unreachable!()
        };
        let mut failed = false;
        for (result, cmd) in results.iter_mut().zip(commands) {
            self.ready += 1;
            if self.progress != Progress::Active {
                continue;
            }
            let error = self.command(&cmd, failed, dispatch)?;
            result.ok = error.is_none();
            result.error = error.map(str::to_owned);
            failed |= !result.ok;
            if !result.ok {
                let kind = &cmd.kind;
                let coords = cmd.at.map(|p| (p.x, p.y)).or(cmd.x.zip(cmd.y));
                eprintln!("Preview only  {kind:?}  video coordinates {coords:?}");
            }
        }
        Ok(Some(reply))
    }

    fn command(
        &mut self,
        cmd: &CommandBody,
        failed: bool,
        dispatch: &mut impl FnMut(&str, Value) -> bool,
    ) -> Result<Option<&'static str>> {
        use CommandKind::*;
        if self.interactive && matches!(cmd.kind, TaskFinish) {
            self.progress = Progress::TaskEnded;
        } else if matches!(cmd.kind, Stop | Hangup | TaskFinish) {
            self.progress = Progress::Closed;
        }
        if matches!(cmd.kind, Confirm | CancelConfirmation) {
            self.progress = Progress::Closed;
            return Ok(Some("confirmation_denied"));
        }
        if let Other(kind) = &cmd.kind
            && matches!(
                kind.as_str(),
                "pause" | "computer.pause" | "error" | "computer.error"
            )
        {
            self.progress = Progress::Closed;
            return Ok(Some("session_paused"));
        }
        if !self.pending_checks.is_empty() {
            return Ok(Some("safety_pending"));
        }
        let accepted = match cmd.kind {
            Move | Click | Drag | Scroll | Press | Hotkey | Text => {
                // Declined commands must not trigger dependent gestures.
                if failed {
                    return Ok(Some("skipped_after_failure"));
                }
                dispatch("gesture", serde_json::to_value(cmd)?)
            }
            _ => {
                let Some(shape) = draw::shape(cmd) else {
                    return Ok(Some("unsupported_command"));
                };
                self.draw(shape, dispatch)
            }
        };
        Ok((!accepted).then_some("preview_only"))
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
        p.handle_with(event("computer.label", "first", "A blue square"), |_, _| {
            true
        })?;
        p.handle_with(event("computer.label", "stale", "Suppressed"), |_, _| false)?;
        p.handle(event("computer.stop", "last", ""))?;
        assert_eq!(p.label.as_deref(), Some("A blue square"));
        assert!(p.finished());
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

    fn ready(commands: Value) -> ServerEvent {
        let updates: Vec<_> = commands
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, cmd)| json!({"op":"ready","command_id":i.to_string(),"command":cmd}))
            .collect();
        serde_json::from_value(json!({"type":"computer.commands","updates":updates})).unwrap()
    }

    #[test]
    fn interactive_finish_ends_the_task_and_skips_the_rest_of_the_batch() -> Result<()> {
        let mut state = Preview::new(true);
        let commands = ready(json!([
            {"type":"computer.task.finish","text":"Done"},
            {"type":"computer.press","key":"Return"}
        ]));
        let reply = state
            .handle_with(commands, |kind, _| {
                assert_eq!(kind, "draw");
                true
            })?
            .unwrap();
        assert!(state.take_task_end());
        assert!(!state.take_task_end() && !state.finished());
        assert_eq!(
            serde_json::to_value(reply)?["results"][1]["status"],
            "failed"
        );
        Ok(())
    }

    #[test]
    fn gesture_results_require_local_acceptance() -> Result<()> {
        let mut p = Preview::default();
        let mut sent = vec![];
        let commands = ready(json!([
            {"type":"computer.press","key":"Enter"},
            {"type":"computer.hotkey","name":"ctrl+a"},
            {"type":"computer.click","x":10,"y":20},
            {"type":"computer.text","text":"never type this"}
        ]));
        let reply = p
            .handle_with(commands, |kind, value| {
                assert_eq!(kind, "gesture");
                sent.push(value);
                sent.len() < 3
            })?
            .unwrap();
        assert_eq!(
            sent,
            vec![
                json!({"type":"press","key":"Enter"}),
                json!({"type":"hotkey","name":"ctrl+a"}),
                json!({"type":"click","x":10.0,"y":20.0}),
            ]
        );
        let wire = serde_json::to_value(reply)?;
        assert_eq!(
            wire["results"],
            json!([
                {"command_id":"0","status":"succeeded"},
                {"command_id":"1","status":"succeeded"},
                {"command_id":"2","status":"failed","code":"preview_only"},
                {"command_id":"3","status":"failed","code":"skipped_after_failure"}
            ])
        );
        Ok(())
    }

    #[test]
    fn overlays_use_flat_coordinates_and_preserve_label_ids() -> Result<()> {
        let mut p = Preview::default();
        let mut shapes = vec![];
        let mut dispatch = |kind: &str, shape: Value| {
            assert_eq!(kind, "draw");
            shapes.push(shape);
            true
        };
        p.handle_with(
            serde_json::from_value(json!({
                "type":"computer.label.updated","label_id":"tip","title":"First"
            }))?,
            &mut dispatch,
        )?;
        let commands = ready(json!([
            {"type":"computer.label","at":[5,9],"title":"Next","drawing_id":"tip"},
            {"type":"computer.box","from":[9,14],"to":[1,2]},
            {"type":"computer.rect","origin":[1,2],"size":{"width":8,"height":12}},
            {"type":"computer.line","from":[1,2],"to":[3,4]},
            {"type":"computer.ink","tool":"pen","points":["1,2","3,4"]},
            {"type":"computer.annotations.clear"},
            {"type":"computer.task.finish","text":"Done"},
            {"type":"computer.click","x":10,"y":20}
        ]));
        let reply = p.handle_with(commands, dispatch)?.unwrap();
        assert_eq!(
            shapes,
            vec![
                json!({"type":"label","text":"First","id":"tip"}),
                json!({"type":"label","text":"Next","id":"tip","x":5.0,"y":9.0}),
                json!({"type":"rect","x":1.0,"y":2.0,"width":8.0,"height":12.0}),
                json!({"type":"rect","x":1.0,"y":2.0,"width":8.0,"height":12.0}),
                json!({"type":"arrow","x":1.0,"y":2.0,"end_x":3.0,"end_y":4.0}),
                json!({"type":"ink","points":[[1.0,2.0],[3.0,4.0]]}),
                json!({"type":"clear"}),
                json!({"type":"label","text":"Done"}),
            ]
        );
        assert!(p.finished());
        assert_eq!(p.label.as_deref(), Some("Done"));
        let wire = serde_json::to_value(reply)?;
        assert_eq!(wire["results"][6]["status"], "succeeded");
        assert_eq!(wire["results"][7]["status"], "failed");
        Ok(())
    }

    #[test]
    fn hosted_clear_only_affects_feedback() -> Result<()> {
        let mut p = Preview::default();
        let commands = ready(json!([
            {"type":"computer.clear"},
            {"type":"computer.clear","drawing_id":"tip"},
            {"type":"computer.clear.clipboard"}
        ]));
        let mut shapes = vec![];
        let reply = p
            .handle_with(commands, |kind, value| {
                assert_eq!(kind, "draw");
                shapes.push(value);
                true
            })?
            .unwrap();
        assert_eq!(
            shapes,
            [json!({"type":"clear"}), json!({"type":"clear","id":"tip"})]
        );
        let wire = serde_json::to_value(reply)?;
        assert_eq!(wire["results"][0]["status"], "succeeded");
        assert_eq!(wire["results"][2]["status"], "failed");
        Ok(())
    }

    #[test]
    fn validation_precedes_actions_even_for_late_cancellations() -> Result<()> {
        for op in ["cancelled", "ready"] {
            let mut p = Preview::default();
            let batch = serde_json::from_value(json!({"type":"computer.commands","updates":[
                {"op":"ready","id":"first","command":{"type":"press","key":"a"}},
                {"op":"ready","id":"second","command":{"type":"press","key":"b"}},
                {"op":op,"id":"second","command":{"type":"press","key":"b"}}
            ]}))?;
            assert!(matches!(
                p.handle_with(batch, |_, _| panic!())?,
                Some(ClientEvent::ComputerInputNack { .. })
            ));
            assert_eq!(p.ready, 0);
        }
        Ok(())
    }

    #[test]
    fn oversized_result_batch_is_rejected_before_any_gesture() -> Result<()> {
        // Each tiny incoming update can require a much larger failed result.
        let commands = ready(Value::Array(vec![json!({"type":"click"}); 900]));
        assert!(serde_json::to_vec(&commands)?.len() <= opendyv_protocol::MAX_EVENT_BYTES);
        let mut p = Preview::default();
        let reply = p.handle_with(commands, |_, _| panic!())?;
        assert!(matches!(
            reply,
            Some(ClientEvent::ComputerInputNack { reason, .. }) if reason == "results_too_large"
        ));
        assert_eq!(p.ready, 0);
        Ok(())
    }

    #[test]
    fn malformed_or_unsupported_drawings_are_never_forwarded() -> Result<()> {
        let commands = ready(json!([
            {"type":"computer.rect","origin":[0,0],"size":[10,-2]},
            {"type":"computer.line","from":[5,6]},
            {"type":"computer.ink","tool":"eraser","points":[[10,8],[20,5]]},
            {"type":"computer.ink","tool":"pen","gesture":"paste","points":[[10,8],[20,5]]},
            {"type":"computer.circle","center":[20,10],"radius":0}
        ]));
        let mut p = Preview::default();
        let reply = p.handle_with(commands, |_, _| panic!())?.unwrap();
        let wire = serde_json::to_value(reply)?;
        assert!(
            wire["results"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["status"] == "failed")
        );
        Ok(())
    }

    #[test]
    fn pending_checks_are_independent_and_cannot_replay_actions() -> Result<()> {
        let mut p = Preview::default();
        for id in ["one", "two"] {
            p.handle(ServerEvent::ComputerSafetyStarted {
                check_id: Some(id.into()),
            })?;
        }
        let allowed = |id: &str| ServerEvent::ComputerSafetyFinished {
            check_id: Some(id.into()),
            outcome: SafetyOutcome::Allowed,
            explanation: None,
        };
        p.handle(allowed("two"))?;
        let reply = p.handle_with(batch("ready"), |_, _| panic!())?.unwrap();
        assert_eq!(
            serde_json::to_value(reply)?["results"][0]["code"],
            "safety_pending"
        );
        p.handle(allowed("one"))?;
        assert!(matches!(
            p.handle_with(batch("ready"), |_, _| panic!())?,
            Some(ClientEvent::ComputerInputNack { .. })
        ));
        let fresh = ready(json!([{"type":"computer.move","x":2,"y":3}]));
        let reply = p.handle_with(fresh, |kind, _| kind == "gesture")?.unwrap();
        assert_eq!(
            serde_json::to_value(reply)?["results"][0]["status"],
            "succeeded"
        );
        Ok(())
    }

    #[test]
    fn confirmations_pause_and_unsupported_commands_never_authorize_input() -> Result<()> {
        for kind in [
            "computer.confirm",
            "computer.pause",
            "computer.inspect",
            "computer.hold",
        ] {
            let mut p = Preview::default();
            let commands = ready(json!([{"type":kind},{"type":"computer.press","key":"Enter"}]));
            let reply = p.handle_with(commands, |_, _| panic!())?.unwrap();
            let results = serde_json::to_value(reply)?;
            assert_eq!(results["results"][0]["status"], "failed");
            assert_eq!(results["results"][1]["status"], "failed");
            if matches!(kind, "computer.confirm" | "computer.pause") {
                assert!(p.finished());
            }
        }
        let mut p = Preview::default();
        assert!(
            p.handle(ServerEvent::ComputerSafetyFinished {
                check_id: None,
                outcome: SafetyOutcome::Blocked,
                explanation: None
            })
            .is_err()
        );
        assert!(p.handle_with(batch("ready"), |_, _| panic!()).is_err());
        Ok(())
    }
}
