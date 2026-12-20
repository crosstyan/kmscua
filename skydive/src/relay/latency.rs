//! Two real WebRTC peers separated by a delayed, local-only SOCKS datagram
//! forwarder. The existing proxy test separately covers authentication and STUN.
use super::*;
use crate::loopback::Scenario;
use opendyv_transceiver::TransceiverPeer;
use tokio::net::TcpListener;

fn local_candidate(sdp: &str) -> SocketAddrV4 {
    let addr = sdp.lines().find_map(candidate).unwrap();
    assert!(addr.ip().is_loopback());
    addr
}

// Queue datagrams in arrival order so a whole flight incurs one link delay.
async fn forward(
    src: Arc<UdpSocket>,
    dst: Arc<UdpSocket>,
    server: Option<SocketAddrV4>,
    endpoint: SocketAddrV4,
    delay: Duration,
) -> Result<()> {
    let mut buf = vec![0; 65536];
    let mut pending = std::collections::VecDeque::<(tokio::time::Instant, Vec<u8>)>::new();
    loop {
        let next = pending.front().map(|p| p.0);
        tokio::select! {
            biased;
            _ = async { tokio::time::sleep_until(next.unwrap()).await }, if next.is_some() => {
                let packet = pending.pop_front().unwrap().1;
                if let Some(server) = server {
                    // A local ICMP port-unreachable after server shutdown must
                    // not discard its last in-flight message on the reverse leg.
                    dst.send_to(&packet, server).await?;
                } else {
                    dst.send(&packet).await?;
                }
            }
            n = src.recv(&mut buf) => {
                let data = &buf[..n?];
                let packet = if server.is_none() {
                    [header(endpoint).as_slice(), data].concat()
                } else {
                    assert_eq!(source(data),Some(endpoint));
                    data[PREFIX..].to_vec()
                };
                pending.push_back((tokio::time::Instant::now()+delay,packet));
            }
        }
    }
}

#[tokio::test]
async fn delayed_channel() -> Result<()> {
    check(false, Scenario::SetupOnly).await
}

#[tokio::test]
async fn delayed_ice_lite_channel() -> Result<()> {
    check(true, Scenario::SetupOnly).await
}

#[tokio::test]
async fn early_service_rejection_survives_delayed_channel() -> Result<()> {
    check(true, Scenario::RejectPlatform).await
}

async fn check(lite: bool, scenario: Scenario) -> Result<()> {
    let rejected = matches!(scenario, Scenario::RejectPlatform);
    let delay = Duration::from_millis(220);
    let mut client = TransceiverPeer::create(crate::peer_config()).await?;
    let mut events = client.take_event_receiver().unwrap();
    let offer = client.create_offer_sdp(Duration::from_secs(2)).await?;
    let local = local_candidate(&offer);
    let remote = Arc::new(UdpSocket::bind((LOCAL, 0)).await?);
    let alias = SocketAddrV4::new(LOCAL, remote.local_addr()?.port());
    let (answer, _server) = crate::loopback::answer_with_mode(
        &rewrite(&offer, &HashMap::from([(local, alias)]), false),
        scenario,
        lite,
    )
    .await?;
    assert_eq!(answer.lines().any(|s| s == "a=ice-lite"), lite);
    let server = local_candidate(&answer);
    let listener = TcpListener::bind((LOCAL, 0)).await?;
    let control = TcpStream::connect(listener.local_addr()?).await?;
    let _accepted = listener.accept().await?;
    let udp = Arc::new(UdpSocket::bind((LOCAL, 0)).await?);
    let socks = Arc::new(UdpSocket::bind((LOCAL, 0)).await?);
    udp.connect(socks.local_addr()?).await?;
    socks.connect(udp.local_addr()?).await?;
    let mut relay = Relay {
        transport: Transport::Socks5(Association { control, udp }),
        local,
        tasks: JoinSet::new(),
        sent: Arc::default(),
        received: Arc::default(),
        ignored: Arc::default(),
    };
    let endpoint = "1.1.1.1:4000".parse()?;
    let answer = rewrite(&answer, &HashMap::from([(server, endpoint)]), false);
    let answer = relay.route(&answer).await?;
    relay.tasks.spawn(forward(
        socks.clone(),
        remote.clone(),
        Some(server),
        endpoint,
        delay,
    ));
    relay
        .tasks
        .spawn(forward(remote, socks, None, endpoint, delay));
    let result = tokio::select! {
        result = relay.failure() => return result,
        result = crate::start_session(&mut client, &mut events, answer, "offline", false) => result,
    };
    if rejected {
        let message = result.unwrap_err().to_string();
        assert!(
            message.contains("rejected the requested platform"),
            "{message}"
        );
        assert!(!message.contains("private@example.com"));
    } else {
        result?;
    }
    assert!(relay.received.application.load(Relaxed) > 0);
    assert_eq!(relay.ignored.load(Relaxed), 0);
    client.close().await?;

    Ok(())
}
