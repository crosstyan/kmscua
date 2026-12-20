//! Optional, unprivileged Skydive network process. No kmscua socket, input
//! backend or microphone. Stdio carries frame requests and local receipts.
mod controller;
mod diagnostics;
mod events;
mod exit;
mod loopback;
mod netns;
mod pion;
mod relay;
mod signaling;
mod video;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use opendyv_protocol::{ClientEvent, ServerEvent};
use opendyv_transceiver::{PeerConfig, TransceiverPeer};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc::Receiver,
    time::{MissedTickBehavior, interval, timeout},
};

#[derive(Parser)]
struct Config {
    /// Use ChatGPT sign-in and the hosted service. Default is local loopback.
    #[arg(long)]
    connect: bool,
    /// Use the optional Pion setup probe. Hosted checks require --check-connection.
    #[arg(long)]
    pion: bool,
    /// Stream video and events with the Pion peer over private pipes.
    #[arg(long, conflicts_with_all = ["pion", "check_proxy", "check_connection"])]
    pion_preview: bool,
    /// Use a pinned remote Pion peer via relayed SSH. Never falls back to local UDP.
    #[arg(long, value_name = "SSH_ALIAS")]
    exit: Option<String>,
    /// Route STUN, UDP media, and signaling directly over a Cage L3 TUN interface.
    #[arg(
        long,
        value_name = "IFACE",
        env = "KMSCUA_SKYDIVE_TUN",
        conflicts_with = "exit"
    )]
    netns_tun: Option<String>,
    /// Test proxied or TUN STUN and offer privacy without accessing sign-in or Skydive.
    #[arg(long, conflicts_with = "connect")]
    check_proxy: bool,
    /// Connect and stop at session.created. No prompt or frames.
    #[arg(long, requires = "connect")]
    check_connection: bool,
    /// Request the macOS computer protocol in the hosted offer.
    #[arg(long, requires = "connect", conflicts_with = "check_proxy")]
    macos_compat: bool,
    /// Describe GNOME and its shortcuts in session.context.
    #[arg(long, requires = "connect", conflicts_with = "check_proxy")]
    gnome: bool,
    /// Use the versioned frame and action protocol with a local controller.
    #[arg(long)]
    managed: bool,
    /// Allow follow-up instructions in the local simulator.
    #[arg(long, requires = "managed")]
    interactive: bool,
    /// Request pen and clear events when a renderer is connected.
    #[arg(long, requires = "managed")]
    ink: bool,
    /// Use Linux shortcuts on a dedicated, headless desktop.
    #[arg(long, conflicts_with = "gnome")]
    private_desktop: bool,
    /// Return the last nonempty label after the frame requests.
    #[arg(long)]
    return_label: bool,
    #[arg(long, default_value_t = 640)]
    width: usize,
    #[arg(long, default_value_t = 360)]
    height: usize,
    #[arg(long,default_value_t=12,value_parser=clap::value_parser!(u8).range(1..=30))]
    fps: u8,
    #[arg(long,default_value_t=30,value_parser=clap::value_parser!(u16).range(1..=300))]
    seconds: u16,
}

async fn rejection(rx: &mut Receiver<ServerEvent>) -> Option<anyhow::Error> {
    while let Some(event) = rx.recv().await {
        if let ServerEvent::Error { code, message } = event {
            return Some(signaling::service_error(code, message));
        }
    }
    None
}

async fn created(rx: &mut Receiver<ServerEvent>, expected: &str, other: &mut usize) -> Result<()> {
    while let Some(event) = rx.recv().await {
        if session_created(event, expected)? {
            return Ok(());
        }
        *other += 1;
    }
    bail!("connection closed during startup")
}

fn session_created(event: ServerEvent, expected: &str) -> Result<bool> {
    match event {
        ServerEvent::SessionCreated { session, .. } => {
            ensure!(
                session["id"].as_str() == Some(expected),
                "Skydive session ID mismatch"
            );
            Ok(true)
        }
        ServerEvent::Error { code, message } => Err(signaling::service_error(code, message)),
        ServerEvent::SessionClosed { reason, .. } => {
            bail!("session closed during startup ({reason:?})")
        }
        _ => Ok(false),
    }
}

async fn preview(
    peer: &mut TransceiverPeer,
    config: &Config,
    video: video::Video,
    prompt: String,
) -> Result<()> {
    let rx = peer.take_event_receiver().context("missing data channel")?;
    let offer = peer.create_offer_sdp(Duration::from_secs(4)).await?;
    if config.connect || config.check_proxy {
        let (mut relay, offer, transport) = if let Some(iface) = config.netns_tun.as_deref() {
            let stun = relay::stun()?
                .context("set KMSCUA_SKYDIVE_STUN to a public IPv4:port for --netns-tun")?;
            let (relay, offer, iface_ip) =
                relay::Relay::start_netns_tun(iface, stun, &offer).await?;
            let transport = match relay::optional_proxy()? {
                Some(proxy) => signaling::Transport::Proxy(proxy),
                None => signaling::Transport::Direct(iface_ip),
            };
            (relay, offer, transport)
        } else {
            let proxy = relay::proxy()?;
            let (relay, offer) = relay::Relay::start(proxy, relay::stun()?, &offer).await?;
            (relay, offer, signaling::Transport::Proxy(proxy))
        };
        if config.check_proxy {
            if config.netns_tun.is_some() {
                eprintln!("Offer contains only the TUN STUN mapping and unspecified addresses.");
            } else {
                eprintln!("Offer contains only the proxy mapping and unspecified addresses.");
            }
            return Ok(());
        }
        let answer = signaling::exchange(offer, transport, config).await?;
        eprintln!("Skydive returned a WebRTC answer. Waiting for the data channel.");
        let answer_sdp = relay.route(&answer.transport.sdp).await?;
        tokio::select! {
            result = session(peer, config, video, prompt, rx, answer_sdp, &answer.session.id) => result,
            result = relay.failure() => result,
        }
    } else {
        let (answer, server) = loopback::answer(&offer, loopback::scenario(config)).await?;
        session(peer, config, video, prompt, rx, answer, "offline").await?;
        if config.interactive {
            // The simulator listens for follow-ups until we disconnect.
            let _ = timeout(Duration::from_secs(2), peer.close()).await;
        }
        timeout(Duration::from_secs(3), server)
            .await
            .context("loopback peer stalled")???;
        Ok(())
    }
}

async fn start_session(
    peer: &mut TransceiverPeer,
    rx: &mut Receiver<ServerEvent>,
    answer: String,
    id: &str,
    hosted: bool,
) -> Result<()> {
    peer.apply_answer_sdp(answer)
        .await
        .context("invalid WebRTC answer")?;
    if let Err(error) = peer
        .wait_for_data_channel_open(Duration::from_secs(12))
        .await
    {
        // A server rejection can race the transport close notification.
        if let Ok(Some(reason)) = timeout(Duration::from_millis(300), rejection(rx)).await {
            return Err(reason);
        }
        return Err(error).with_context(|| {
            format!(
                "WebRTC data channel unavailable (ICE {:?}, peer {:?})",
                peer.ice_connection_state(),
                peer.connection_state()
            )
        });
    }
    if hosted {
        eprintln!("Skydive data channel open. Waiting for session creation.");
    }
    let mut other = 0;
    timeout(Duration::from_secs(15), created(rx, id, &mut other))
        .await
        .with_context(|| format!(
            "no session.created (ICE {:?}, peer {:?}, other events = {other}, parse errors = {})",
            peer.ice_connection_state(), peer.connection_state(), diagnostics::rejected()
        ))??;
    Ok(())
}

async fn session(
    peer: &mut TransceiverPeer,
    config: &Config,
    video: video::Video,
    prompt: String,
    mut rx: Receiver<ServerEvent>,
    answer: String,
    id: &str,
) -> Result<()> {
    start_session(peer, &mut rx, answer, id, config.connect).await?;
    eprintln!(
        "{} connected. Microphone disabled.",
        if config.connect {
            "Skydive"
        } else {
            "Loopback preview"
        }
    );
    if config.check_connection {
        eprintln!("Session confirmed. Closing without sending a prompt or video.");
        return Ok(());
    }
    stream(config, video, prompt, rx, Sender::Rust(peer)).await
}

enum Sender<'a> {
    Rust(&'a TransceiverPeer),
    Pion(&'a mut tokio::process::ChildStdin),
}

impl Sender<'_> {
    async fn event(&mut self, event: &ClientEvent) -> Result<()> {
        match self {
            Self::Rust(peer) => peer.send_event(event).await?,
            Self::Pion(pipe) => pion::write_frame(pipe, b'T', &event.to_wire_bytes()?).await?,
        }
        Ok(())
    }
    async fn frame(&mut self, data: Vec<u8>, period: Duration) -> Result<()> {
        match self {
            Self::Rust(peer) => peer.write_h264_frame(data.into(), period).await?,
            Self::Pion(pipe) => pion::write_frame(pipe, b'V', &data).await?,
        }
        Ok(())
    }
}

async fn stream(
    config: &Config,
    mut video: video::Video,
    prompt: String,
    mut rx: Receiver<ServerEvent>,
    mut sender: Sender<'_>,
) -> Result<()> {
    let period = Duration::from_secs_f64(1. / f64::from(config.fps));
    let mut ticker = interval(period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut state = events::Preview::new(config.interactive);
    let mut controller = controller::Controller::default();
    let mut frames = 0;
    let mut input = tokio::io::stdin();
    let mut output = tokio::io::stdout();
    let deadline = tokio::time::sleep(Duration::from_secs(config.seconds.into()));
    tokio::pin!(deadline);
    let watcher = match &sender {
        Sender::Rust(peer) => Some(peer.closed_watcher()),
        Sender::Pion(_) => None,
    };
    let disconnected = async move {
        if let Some(mut closed) = watcher {
            let _ = closed.wait_for(|v| *v).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(disconnected);
    while !state.finished {
        tokio::select! {
            biased;
            _ = &mut deadline => {
                eprintln!("Preview time limit reached");
                break;
            }
            event = rx.recv() => {
                let event = event.context("data channel disconnected")?;
                if controller.accepted(&event) { continue; }
                let mut failure = None;
                let reply = state.handle_with(event, |kind, value| {
                    if !config.managed {
                        if kind == "draw" && let Some(text) = value["text"].as_str() {
                            eprintln!("Skydive  {text:?}");
                            return true;
                        }
                        return false;
                    }
                    if failure.is_some() { return false; }
                    match controller.dispatch(kind, value) {
                        Ok(result) => result,
                        Err(error) => {
                            failure = Some(error);
                            false
                        }
                    }
                })?;
                if let Some(error) = failure { return Err(error); }
                if state.task_finished {
                    controller.disarm();
                    state.task_finished = false;
                    eprintln!("Task ended. Send a new instruction to continue.");
                }
                if let Some(reply) = reply { sender.event(&reply).await?; }
            }
            _ = &mut disconnected => bail!("Skydive transport closed"),
            _ = ticker.tick() => {
                // Only one outstanding request, even if encoding falls behind.
                let tick = timeout(Duration::from_secs(6), async {
                    output.write_all(b"F").await?;
                    output.flush().await?;
                    let tick = if config.managed {
                        controller.tick(&mut input).await?
                    } else {
                        controller::Tick::Frame(None)
                    };
                    if matches!(tick, controller::Tick::Frame(_)) {
                        input.read_exact(&mut video.rgba).await?;
                    }
                    Ok::<_, anyhow::Error>(tick)
                }).await.context("frame producer stalled")??;
                let controller::Tick::Frame(text) = tick else { continue };
                let bytes = video.encode()?;
                sender.frame(bytes, period).await?;
                frames += 1;
                let first = frames == 1 && (!config.managed || controller.initial());
                if let Some(text) = text.as_deref().or(first.then_some(prompt.as_str())) {
                    let event = ClientEvent::text_prompt(text);
                    controller.submitting(&event);
                    sender.event(&event).await?;
                }
            }
        }
    }
    ensure!(frames > 0, "session ended before video delivery");
    if !config.connect {
        if let Sender::Rust(peer) = sender {
            ensure!(
                peer.audio_send_diagnostics().successful_writes == 0
                    && peer
                        .audio_transport_stats()
                        .await
                        .is_none_or(|stats| stats.packets_sent == 0),
                "unexpected outgoing audio"
            );
        }
        ensure!(
            config.interactive || state.ready > 0,
            "loopback did not exercise video and command handling"
        );
    }
    if config.return_label
        && let Some(label) = state.label
    {
        output.write_all(b"L").await?;
        output.write_u32_le(label.len().try_into()?).await?;
        output.write_all(label.as_bytes()).await?;
        output.flush().await?;
    }
    eprintln!(
        "Preview ended. Video frames sent = {frames}, commands previewed = {}, {}.",
        state.ready,
        if config.managed {
            "controller handled requests"
        } else {
            "no input injected"
        }
    );
    Ok(())
}

fn peer_config() -> PeerConfig {
    PeerConfig {
        // No host interfaces, multicast DNS or direct STUN, even in hosted mode.
        loopback_only: true,
        ice_servers: Vec::new(),
        // opendyv treats a single ICE disconnect during startup as terminal.
        // Give a delayed proxy more than two keepalive intervals to recover.
        ice_keepalive_interval: Some(Duration::from_secs(1)),
        ice_disconnected_timeout: Some(Duration::from_secs(10)),
        // The endpoint expects m=audio even for text prompts. This creates
        // an empty RTP track. There is no audio device or Opus producer.
        enable_audio: true,
        ..Default::default()
    }
}

async fn run(config: Config) -> Result<()> {
    ensure!(
        config.exit.is_none()
            || ((config.pion || config.pion_preview) && (config.check_proxy || config.connect)),
        "--exit requires Pion and either --connect or --check-proxy"
    );
    if config.pion {
        ensure!(
            !config.connect || config.check_connection,
            "Pion is setup-only. Use --connect --check-connection"
        );
        return tokio::select! {
            result = timeout(Duration::from_secs(60),pion::run(&config,None)) => result.context("Pion probe timed out")?,
            _ = tokio::signal::ctrl_c() => Ok(()),
        };
    }
    let video = video::Video::new(config.width, config.height, config.fps)?;
    let prompt = if config.check_proxy || config.check_connection {
        String::new()
    } else {
        let mut input = tokio::io::stdin();
        let len = input.read_u32_le().await? as usize;
        ensure!((1..=16384).contains(&len), "invalid prompt length");
        let mut buf = vec![0; len];
        input.read_exact(&mut buf).await?;
        String::from_utf8(buf).context("invalid prompt encoding")?
    };
    if config.pion_preview {
        let limit = Duration::from_secs(60 + u64::from(config.seconds));
        return tokio::select! {
            result=timeout(limit,pion::run(&config,Some((video,prompt)))) => result.context("Pion preview timed out")?,
            _ = tokio::signal::ctrl_c()=>Ok(()),
        };
    }
    let mut peer = TransceiverPeer::create(peer_config()).await?;
    drop(peer.take_audio_receiver());
    let limit = Duration::from_secs(60 + u64::from(config.seconds));
    let result = tokio::select! {
        r = timeout(limit, preview(&mut peer, &config, video, prompt)) => r.context("session timed out")?,
        _ = tokio::signal::ctrl_c() => Ok(()),
    };
    let _ = timeout(Duration::from_secs(3), peer.close()).await;
    result
}

fn main() -> Result<()> {
    tracing::subscriber::set_global_default(diagnostics::Startup)?;
    let rt = tokio::runtime::Runtime::new()?;
    let result = rt.block_on(run(Config::parse()));
    // A peer disconnect must not wait on a pending stdin read.
    rt.shutdown_timeout(Duration::from_secs(1));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn queued_rejection_survives_disconnect() {
        let (tx, mut rx) = mpsc::channel(2);
        tx.try_send(ServerEvent::Unknown).unwrap();
        tx.try_send(ServerEvent::Error {
            code: Some("invalid_value".into()),
            message: Some("unsupported platform for user@example.com".into()),
        })
        .unwrap();
        drop(tx);
        assert_eq!(
            rejection(&mut rx).await.unwrap().to_string(),
            "Skydive rejected the requested platform. Use cua live for API inference."
        );
    }

    #[test]
    fn macos_compat_requires_hosted_offer() {
        for flags in [vec![], vec!["--check-connection"], vec!["--check-proxy"]] {
            assert!(
                Config::try_parse_from(["probe", "--macos-compat"].into_iter().chain(flags))
                    .is_err()
            );
        }
        let args = ["probe", "--connect", "--check-connection"];
        assert!(!Config::try_parse_from(args).unwrap().macos_compat);
        assert!(
            Config::try_parse_from(args.into_iter().chain(["--pion", "--macos-compat"]))
                .unwrap()
                .macos_compat
        );
    }

    #[tokio::test]
    async fn require_matching_session_before_first_frame() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(
            serde_json::from_str(r#"{"type":"session.created","session":{"id":"unrelated"}}"#)
                .unwrap(),
        )
        .unwrap();
        assert!(created(&mut rx, "expected", &mut 0).await.is_err());
    }

    #[test]
    fn netns_tun_flag_conflicts_with_exit() {
        let parsed = Config::try_parse_from(["probe", "--netns-tun", "tun0", "--check-proxy"])
            .unwrap();
        assert_eq!(parsed.netns_tun.as_deref(), Some("tun0"));
        assert!(
            Config::try_parse_from([
                "probe",
                "--netns-tun",
                "tun0",
                "--exit",
                "ft",
                "--pion",
                "--check-proxy",
            ])
            .is_err()
        );
    }
}
