use anyhow::{ensure, Context, Result};
use kmscua_proto::Client;
use std::{
    io::{self, BufRead, Read},
    os::unix::net::UnixStream,
    process::Child,
    sync::{Arc, Mutex, Weak},
    thread,
    time::Duration,
};

enum Phase {
    Running { watch: Option<UnixStream>, correction: Option<String> },
    Paused,
    Stopped,
}

struct State {
    generation: u64,
    phase: Phase,
}

impl State {
    fn enter(&mut self, phase: Phase) {
        self.generation += 1;
        self.phase = phase;
    }

    fn poll(&mut self) {
        if let Phase::Running { watch: Some(watch), .. } = &mut self.phase {
            // The daemon closes the pipe on device loss or monitor failure.
            if !matches!(watch.read(&mut [0]), Err(e) if e.kind() == io::ErrorKind::WouldBlock) {
                self.enter(Phase::Paused);
                eprintln!(
                    "Paused on seat activity or monitor loss. Resume locally with a new instruction."
                );
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Control {
    inner: Arc<Mutex<State>>,
    transport: Weak<Mutex<Child>>,
    physical: Option<Client>,
    execute: bool,
}

fn watch(client: &Client) -> Result<UnixStream> {
    let stream = client
        .activity_watch()
        .context("cannot arm physical input without a seat activity monitor")?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}

impl Control {
    pub(crate) fn new(
        transport: Weak<Mutex<Child>>,
        physical: Option<Client>,
        execute: bool,
    ) -> Result<Self> {
        let watch = physical.as_ref().map(watch).transpose()?;
        Ok(Self {
            transport,
            execute,
            physical,
            inner: Arc::new(Mutex::new(State {
                generation: 1,
                phase: Phase::Running { watch, correction: None },
            })),
        })
    }

    pub(crate) fn stop(&self) {
        let mut s = self.inner.lock().unwrap();
        s.enter(Phase::Stopped);
        drop(s);
        if let Some(t) = self.transport.upgrade() {
            let _ = t.lock().unwrap().kill();
        }
    }

    pub(crate) fn stopped(&self) -> bool {
        matches!(self.inner.lock().unwrap().phase, Phase::Stopped)
    }

    pub(crate) fn command(&self, line: &str) -> Result<()> {
        let line = line.trim();
        ensure!(line.len() <= 16384, "instruction too long");
        if line == ":stop" {
            self.stop();
            return Ok(());
        }
        let mut s = self.inner.lock().unwrap();
        if matches!(s.phase, Phase::Stopped) || line.is_empty() {
            return Ok(());
        }
        s.poll();
        if line == ":pause" {
            s.enter(Phase::Paused);
            eprintln!("Paused. Frames and actions suspended.");
        } else if line == ":resume" || line.starts_with(":resume ") {
            ensure!(matches!(s.phase, Phase::Paused), "session already running");
            let generation = s.generation;
            drop(s);
            // Let the human's initiating click/Enter key release first.
            if self.physical.is_some() {
                thread::sleep(Duration::from_millis(250));
            }
            let monitor = self.physical.as_ref().map(watch).transpose()?;
            s = self.inner.lock().unwrap();
            ensure!(
                s.generation == generation && matches!(s.phase, Phase::Paused),
                "resume superseded"
            );
            let correction = line
                .strip_prefix(":resume ")
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
            let disarmed = self.execute && correction.is_none();
            s.enter(Phase::Running { watch: monitor, correction });
            if disarmed {
                eprintln!(
                    "Session resumed. Input stays disarmed until a fresh instruction is accepted."
                );
            } else {
                eprintln!("Session resumed");
            }
        } else {
            ensure!(!line.starts_with(':'), "unknown control");
            let Phase::Running { correction, .. } = &mut s.phase else {
                anyhow::bail!("paused, use :resume followed by the new instruction");
            };
            *correction = Some(line.to_owned());
            s.generation += 1;
        }
        Ok(())
    }

    pub(crate) fn interactive(&self) {
        eprintln!(
            "Type a follow-up or :pause, :resume [new instruction], :stop. EOF stops the session."
        );
        let control = self.clone();
        thread::spawn(move || {
            let mut reader = io::stdin().lock();
            loop {
                let mut line = String::new();
                match reader.by_ref().take(16400).read_line(&mut line) {
                    Ok(n) if n > 0 && n < 16400 => {
                        if let Err(e) = control.command(&line) {
                            eprintln!("Control refused: {e}");
                        }
                        if control.stopped() {
                            break;
                        }
                    }
                    _ => {
                        control.stop();
                        break;
                    }
                }
            }
        });
    }

    pub(crate) fn snapshot(&self) -> (u64, bool) {
        let mut s = self.inner.lock().unwrap();
        s.poll();
        (s.generation, !matches!(s.phase, Phase::Running { .. }))
    }

    pub(crate) fn cancelled(&self, generation: u64) -> bool {
        self.snapshot() != (generation, false)
    }

    pub(crate) fn take_prompt(&self, generation: u64) -> Option<Option<String>> {
        let mut s = self.inner.lock().unwrap();
        s.poll();
        if s.generation != generation {
            return None;
        }
        match &mut s.phase {
            Phase::Running { correction, .. } => Some(correction.take()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn corrections_and_takeover_invalidate_old_work() -> Result<()> {
        let c = Control::new(Weak::new(), None, true)?;
        let (mut human, listener) = UnixStream::pair()?;
        listener.set_nonblocking(true)?;
        c.inner.lock().unwrap().phase = Phase::Running { watch: Some(listener), correction: None };
        assert!(!c.cancelled(1));
        human.write_all(&[1])?;
        assert!(c.cancelled(1));
        assert!(c.command("unpause remotely").is_err());
        c.command(":resume next")?;
        let (g, paused) = c.snapshot();
        assert!(!paused);
        assert_eq!(c.take_prompt(g), Some(Some("next".into())));
        c.command("correction")?;
        assert!(c.cancelled(g));
        assert!(c.take_prompt(g).is_none());
        c.command(":stop")?;
        c.command(":resume")?;
        assert!(c.stopped());
        Ok(())
    }
}
