//! Local controller protocol. One outstanding operation at a time. Only the
//! parent knows whether input is enabled, which seat is active or how to draw.
use anyhow::{Context, Result, ensure};
use opendyv_protocol::{ClientEvent, ServerEvent};
use std::io::{Read, Write};
use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Default, PartialEq, Debug)]
enum Permission {
    #[default]
    Disarmed,
    Awaiting(String),
    Armed,
}

#[derive(Default)]
pub struct Controller {
    generation: u64,
    permission: Permission,
}

pub enum Tick {
    Paused,
    Frame(Option<String>),
}

impl Controller {
    pub fn initial(&self) -> bool {
        self.generation == 1
    }

    pub fn disarm(&mut self) {
        self.permission = Permission::Disarmed;
    }

    pub async fn tick(&mut self, input: &mut (impl AsyncRead + Unpin)) -> Result<Tick> {
        let tag = input.read_u8().await?;
        if tag == b'P' {
            self.disarm();
            return Ok(Tick::Paused);
        }
        ensure!(matches!(tag, b'V' | b'T'), "unknown frame reply");
        let generation = input.read_u64_le().await?;
        ensure!(
            generation >= self.generation && generation != 0,
            "invalid controller generation"
        );
        if generation != self.generation {
            self.generation = generation;
            self.disarm();
        }
        let text = if tag == b'T' {
            let size = input.read_u32_le().await? as usize;
            ensure!((1..=16384).contains(&size), "invalid follow-up size");
            let mut text = vec![0; size];
            input.read_exact(&mut text).await?;
            Some(String::from_utf8(text)?)
        } else {
            None
        };
        Ok(Tick::Frame(text))
    }

    pub fn submitting(&mut self, prompt: &ClientEvent) {
        if let ClientEvent::InputTextAppend { event_id, .. } = prompt {
            self.permission = Permission::Awaiting(event_id.clone());
        }
    }

    pub fn accepted(&mut self, event: &ServerEvent) -> bool {
        if let ServerEvent::InputAccepted {
            client_event_id, ..
        } = event
        {
            if matches!(&self.permission, Permission::Awaiting(id) if client_event_id.as_ref() == Some(id)) {
                self.permission = Permission::Armed;
                eprintln!("Skydive accepted the prompt");
            }
            return true;
        }
        false
    }

    pub fn dispatch(&self, kind: &str, value: serde_json::Value) -> Result<bool> {
        let tag = match kind {
            "gesture" if self.permission == Permission::Armed => b'A',
            "draw" => b'D',
            _ => return Ok(false),
        };
        let data = serde_json::to_vec(&value)?;
        ensure!(data.len() <= 65536, "controller message too large");
        // No async stdin read is outstanding here. The pipe has exactly one
        // writer per direction, with a single-byte receipt for each request.
        tokio::task::block_in_place(|| {
            let mut out = std::io::stdout().lock();
            out.write_all(&[tag])?;
            out.write_all(&self.generation.to_le_bytes())?;
            out.write_all(&(data.len() as u32).to_le_bytes())?;
            out.write_all(&data)?;
            out.flush()?;
            let mut ok = [0u8];
            std::io::stdin()
                .read_exact(&mut ok)
                .context("controller disconnected")?;
            ensure!(ok[0] <= 1, "invalid controller result");
            Ok(ok[0] == 1)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn only_the_current_prompt_can_arm_actions() -> Result<()> {
        let mut c = Controller::default();
        let prompt = ClientEvent::text_prompt("new task");
        let accept = |p: &ClientEvent| {
            serde_json::from_value(serde_json::json!({
            "type":"input.accepted","client_event_id":serde_json::to_value(p).unwrap()["event_id"]
        })).unwrap()
        };
        c.submitting(&prompt);
        c.accepted(&accept(&ClientEvent::text_prompt("old task")));
        assert!(matches!(c.permission, Permission::Awaiting(_)));
        c.accepted(&accept(&prompt));
        assert_eq!(c.permission, Permission::Armed);
        c.tick(&mut &b"P"[..]).await?;
        c.accepted(&accept(&prompt));
        assert_eq!(c.permission, Permission::Disarmed);
        let mut next = b"T\x02\0\0\0\0\0\0\0\x02\0\0\0go".as_slice();
        assert!(matches!(c.tick(&mut next).await?, Tick::Frame(Some(s)) if s=="go"));
        assert!(c.tick(&mut &b"V\x01\0\0\0\0\0\0\0"[..]).await.is_err());
        Ok(())
    }
}
