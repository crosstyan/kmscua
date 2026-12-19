//! Optional media peer. Only the Rust parent holds the ChatGPT sign-in and
//! proxy configuration. KSP2 adds H.264 samples and typed events after setup.
use crate::{Config, exit::Exit, loopback, relay, session_created, signaling};
use anyhow::{Context, Result, ensure};
use opendyv_protocol::{MAX_EVENT_BYTES, MAX_OFFER_BYTES, ServerEvent};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout, Command},
    time::timeout,
};

async fn read_frame(output: &mut ChildStdout, limit: usize) -> Result<Vec<u8>> {
    let size = output.read_u32_le().await.context("Pion peer stopped")? as usize;
    ensure!((1..=limit).contains(&size), "invalid Pion message size");
    let mut buf = vec![0; size];
    output.read_exact(&mut buf).await?;
    Ok(buf)
}

pub async fn write_frame(input: &mut ChildStdin, tag: u8, data: &[u8]) -> Result<()> {
    timeout(Duration::from_secs(4), async {
        input.write_u8(tag).await?;
        input.write_u32_le(data.len().try_into()?).await?;
        input.write_all(data).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("Pion writer stalled")?
}

type Preview = (crate::video::Video, String);

async fn session(
    input: &mut ChildStdin,
    output: &mut ChildStdout,
    answer: &str,
    id: &str,
    config: &Config,
    preview: Option<Preview>,
) -> Result<()> {
    ensure!(answer.len() <= MAX_OFFER_BYTES, "oversize Pion answer");
    input.write_u32_le(answer.len() as u32).await?;
    input.write_all(answer.as_bytes()).await?;
    let mut rejected = 0;
    let mut other = 0;
    timeout(Duration::from_secs(28), async {
        loop {
            let data = read_frame(output, MAX_EVENT_BYTES).await?;
            match ServerEvent::parse_wire(&data) {
                Ok(event) => {
                    if session_created(event, id)? {
                        eprintln!("Pion confirmed session.created.");
                        return Ok::<_, anyhow::Error>(());
                    }
                    other += 1;
                }
                Err(_) => rejected += 1,
            }
        }
    })
    .await
    .with_context(|| {
        format!("no session.created with Pion (other events = {other}, parse errors = {rejected})")
    })??;
    let Some((video, prompt)) = preview else {
        eprintln!("Setup only. No prompt or media sent.");
        return Ok(());
    };
    input.write_u8(config.fps).await?;
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    // Keep reading each complete frame across ticker wakeups. Cancelling a
    // partial length-prefixed read would corrupt the next event.
    let receive = async {
        loop {
            let data = read_frame(output, MAX_EVENT_BYTES).await?;
            let event = ServerEvent::parse_wire(&data)
                .map_err(|_| anyhow::anyhow!("malformed Pion event"))?;
            tx.send(event).await.context("preview receiver closed")?;
        }
    };
    tokio::select! {
        result=crate::stream(config,video,prompt,rx,crate::Sender::Pion(input))=> result,
        result=receive=> result,
    }
}

pub async fn run(config: &Config, preview: Option<Preview>) -> Result<()> {
    let exit = config.exit.as_deref().map(Exit::load).transpose()?;
    let mut cmd = match &exit {
        Some(remote) => {
            relay::proxy()?;
            remote.launcher()?
        }
        None => Command::new(std::env::current_exe()?.with_file_name("cua-pion")),
    };
    let mut child = cmd
        .env_clear()
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("start Pion peer (install cua-pion or cua-pion-ssh beside cua-skydive)")?;
    let mut input = child.stdin.take().context("missing Pion input")?;
    let mut output = child.stdout.take().context("missing Pion output")?;
    input
        .write_all(if preview.is_some() { b"KSP2" } else { b"KSP1" })
        .await?;
    let offer = String::from_utf8(read_frame(&mut output, MAX_OFFER_BYTES).await?)?;
    let mut offline = None;
    let result = if let Some(remote) = &exit {
        let offer = remote.offer(&offer)?;
        eprintln!("Pinned exit mapping verified.");
        if config.check_proxy {
            Ok(())
        } else {
            let response = signaling::exchange(offer, relay::proxy()?, config).await?;
            let answer = Exit::answer(&response.transport.sdp)?;
            session(
                &mut input,
                &mut output,
                &answer,
                &response.session.id,
                config,
                preview,
            )
            .await
        }
    } else if config.connect || config.check_proxy {
        let proxy = relay::proxy()?;
        let (mut relay, offer) = relay::Relay::start(proxy, relay::stun()?, &offer).await?;
        if config.check_proxy {
            eprintln!("Pion offer passed proxy and address checks.");
            Ok(())
        } else {
            let response = signaling::exchange(offer, proxy, config).await?;
            let answer = relay.route(&response.transport.sdp).await?;
            tokio::select! {
                result = session(&mut input,&mut output,&answer,&response.session.id,config,preview) => result,
                failure = relay.failure() => failure,
            }
        }
    } else {
        let scenario = if preview.is_some() {
            loopback::scenario(config)
        } else {
            loopback::Scenario::SetupOnly
        };
        let (answer, server) = loopback::answer(&offer, scenario).await?;
        offline = Some(server);
        session(&mut input, &mut output, &answer, "offline", config, preview).await
    };
    drop(input);
    let status = timeout(
        Duration::from_secs(if exit.is_some() { 8 } else { 2 }),
        child.wait(),
    )
    .await;
    result?;
    ensure!(
        status.context("Pion peer shutdown timed out")??.success(),
        "Pion peer exited unsuccessfully"
    );
    if let Some(server) = offline {
        timeout(Duration::from_secs(3), server)
            .await
            .context("loopback close timed out")???;
    }
    Ok(())
}
