//! Offline WebRTC answerer. Only the server's decisions are scripted.
use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use opendyv_protocol::{DATACHANNEL_ID, DATACHANNEL_LABEL};
use opendyv_transceiver::loopback_candidates_only;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::peer_connection::configuration::media_engine::MIME_TYPE_H264;
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};
use webrtc::{
    data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit},
    media_stream::track_remote::{TrackRemote, TrackRemoteEvent},
    peer_connection::{
        MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
        RTCConfigurationBuilder, RTCIceGatheringState, RTCSessionDescription, Registry,
        SettingEngineBuilder, register_default_interceptors,
    },
};

struct Events {
    gathering: watch::Sender<RTCIceGatheringState>,
    video: mpsc::Sender<Arc<dyn TrackRemote>>,
}

#[async_trait]
impl PeerConnectionEventHandler for Events {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        self.gathering.send_replace(state);
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        // The driver queues the first RTP packet after this callback returns.
        if track
            .codings()
            .await
            .iter()
            .any(|c| c.codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H264))
        {
            let _ = self.video.try_send(track);
        }
    }
}

pub(super) fn scenario(config: &crate::Config) -> Scenario {
    if config.interactive {
        Scenario::Interactive
    } else {
        Scenario::Preview((u16::from(config.fps) * config.seconds).min(3))
    }
}

pub(super) enum Scenario {
    Interactive,
    Preview(u16),
    #[cfg(test)]
    SetupOnly,
    #[cfg(test)]
    RejectPlatform,
}

pub(super) async fn answer(
    offer: &str,
    scenario: Scenario,
) -> Result<(String, JoinHandle<Result<()>>)> {
    answer_with_mode(offer, scenario, false).await
}

pub(super) async fn answer_with_mode(
    offer: &str,
    scenario: Scenario,
    lite: bool,
) -> Result<(String, JoinHandle<Result<()>>)> {
    ensure!(
        offer.lines().any(|line| line.starts_with("m=audio ")),
        "missing audio media section"
    );
    let offer = RTCSessionDescription::offer(loopback_candidates_only(offer)?)?;
    let mut media = MediaEngine::default();
    media.register_default_codecs()?;
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let settings = SettingEngineBuilder::default()
        .with_lite(lite)
        .with_include_loopback_candidate(true)
        .with_multicast_dns_mode(MulticastDnsMode::Disabled)
        .build();
    let (gathering, mut gathered) = watch::channel(RTCIceGatheringState::New);
    let (video, tracks) = mpsc::channel(1);
    let pc = PeerConnectionBuilder::new()
        .with_configuration(RTCConfigurationBuilder::new().build())
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_setting_engine(settings)
        .with_handler(Arc::new(Events { gathering, video }))
        .with_udp_addrs(vec!["127.0.0.1:0"])
        .build()
        .await?;
    let dc = pc
        .create_data_channel(
            DATACHANNEL_LABEL,
            Some(RTCDataChannelInit {
                ordered: true,
                negotiated: Some(DATACHANNEL_ID),
                ..Default::default()
            }),
        )
        .await?;
    pc.set_remote_description(offer).await?;
    pc.set_local_description(pc.create_answer(None).await?)
        .await?;
    timeout(
        Duration::from_secs(2),
        gathered.wait_for(|state| *state == RTCIceGatheringState::Complete),
    )
    .await
    .context("loopback ICE gathering timed out")??;
    let sdp = pc
        .local_description()
        .await
        .context("missing loopback answer")?
        .sdp;
    let sdp = loopback_candidates_only(&sdp)?;
    let task = tokio::spawn(async move {
        let outcome = timeout(
            Duration::from_secs(if matches!(scenario, Scenario::Interactive) {
                365
            } else {
                15
            }),
            simulate(dc.as_ref(), tracks, scenario),
        )
        .await;
        let closed = pc.close().await;
        outcome.context("loopback exchange timed out")??;
        closed?;
        Ok(())
    });
    Ok((sdp, task))
}

async fn receive(dc: &dyn DataChannel) -> Result<Value> {
    while let Some(event) = dc.poll().await {
        match event {
            DataChannelEvent::OnMessage(msg) => return Ok(serde_json::from_slice(&msg.data)?),
            DataChannelEvent::OnError | DataChannelEvent::OnClosing | DataChannelEvent::OnClose => {
                break;
            }
            _ => {}
        }
    }
    bail!("loopback data channel closed while awaiting a message")
}

async fn simulate(
    dc: &dyn DataChannel,
    mut tracks: mpsc::Receiver<Arc<dyn TrackRemote>>,
    scenario: Scenario,
) -> Result<()> {
    ensure!(
        matches!(dc.poll().await, Some(DataChannelEvent::OnOpen)),
        "loopback data channel did not open"
    );
    let frames = match scenario {
        Scenario::Interactive => {
            dc.send_text(r#"{"type":"session.created","session":{"id":"offline"}}"#)
                .await?;
            let mut n = 0;
            while let Some(event) = dc.poll().await {
                match event {
                    DataChannelEvent::OnMessage(msg) => {
                        let req: Value = serde_json::from_slice(&msg.data)?;
                        if req["type"] != "input.text.append" {
                            continue;
                        }
                        n += 1;
                        dc.send_text(
                            &json!({"type":"input.accepted","client_event_id":req["event_id"]})
                                .to_string(),
                        )
                        .await?;
                        dc.send_text(&json!({"type":"computer.label.updated","title":format!("Local instruction {n} received")}).to_string()).await?;
                    }
                    DataChannelEvent::OnClose | DataChannelEvent::OnClosing => break,
                    _ => {}
                }
            }
            return Ok(());
        }
        Scenario::Preview(frames) => frames,
        #[cfg(test)]
        Scenario::SetupOnly => 0,
        #[cfg(test)]
        Scenario::RejectPlatform => {
            // A service error can be the first and only channel message.
            dc.send_text(r#"{"type":"error","error":{"code":"invalid_value","message":"Invalid value for session.computer.platform for private@example.com"}}"#).await?;
            sleep(Duration::from_millis(200)).await;
            return Ok(());
        }
    };
    dc.send_text(r#"{"type":"session.created","session":{"id":"offline"}}"#)
        .await?;
    if frames == 0 {
        // The probe closes after verifying session.created. Never request media.
        while let Some(event) = dc.poll().await {
            match event {
                DataChannelEvent::OnClose | DataChannelEvent::OnClosing => break,
                DataChannelEvent::OnMessage(_) => bail!("unexpected prompt from setup probe"),
                _ => {}
            }
        }
        return Ok(());
    }
    let prompt = receive(dc).await?;
    dc.send_text(
        &json!({"type":"input.accepted","client_event_id":prompt["event_id"]}).to_string(),
    )
    .await?;
    ensure!(
        prompt["type"] == "input.text.append",
        "expected input.text.append"
    );

    let track = tracks.recv().await.context("missing H.264 track")?;
    // The last packet of each H.264 access unit carries the RTP marker.
    let mut timestamps = std::collections::HashSet::new();
    while timestamps.len() < usize::from(frames) {
        match track.poll().await {
            Some(TrackRemoteEvent::OnRtpPacket(packet))
                if packet.header.marker && !packet.payload.is_empty() =>
            {
                timestamps.insert(packet.header.timestamp);
            }
            Some(TrackRemoteEvent::OnError | TrackRemoteEvent::OnEnded) | None => {
                bail!("missing H.264 RTP payload")
            }
            _ => {}
        }
    }
    let batch = json!({
        "type": "computer.commands", "batch_seq": 1,
        "updates": [{"op":"ready", "command_id":"demo", "command":{"type":"computer.click", "x":100, "y":80}}]
    });
    dc.send_text(&batch.to_string()).await?;
    let reply = receive(dc).await?;
    ensure!(
        reply["type"] == "computer.command.results"
            && reply["results"]
                .as_array()
                .is_some_and(|results| results.len() == 1)
            && reply["results"][0]["command_id"] == "demo"
            && reply["results"][0]["status"] == "failed",
        "expected a failed preview result for demo"
    );
    dc.send_text(r#"{"type":"session.closed","reason":"server_closed","message":"done"}"#)
        .await?;
    sleep(Duration::from_millis(150)).await;
    Ok(())
}
