//! SOCKS5 UDP ASSOCIATE for a bundled IPv4 WebRTC peer. The peer binds
//! exclusively to loopback. Each remote candidate gets a connected local
//! socket, and all candidates share one SOCKS mapping, including STUN.
//! The relay forwards opaque datagrams. ICE, DTLS and SRTP stay end-to-end.
use anyhow::{Context, Result, bail, ensure};
use rtc::stun::{
    message::{BINDING_REQUEST, BINDING_SUCCESS, Getter, Message, TransactionId},
    xoraddr::XorMappedAddress,
};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddrV4},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
    task::JoinSet,
    time::timeout,
};

const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;
const PREFIX: usize = 10;

fn header(addr: SocketAddrV4) -> [u8; PREFIX] {
    let mut bytes = [0; PREFIX];
    bytes[3] = 1;
    bytes[4..8].copy_from_slice(&addr.ip().octets());
    bytes[8..].copy_from_slice(&addr.port().to_be_bytes());
    bytes
}

fn source(pkt: &[u8]) -> Option<SocketAddrV4> {
    if pkt.len() < PREFIX || pkt[..4] != [0, 0, 0, 1] {
        return None;
    }
    Some(SocketAddrV4::new(
        Ipv4Addr::new(pkt[4], pkt[5], pkt[6], pkt[7]),
        u16::from_be_bytes([pkt[8], pkt[9]]),
    ))
}

pub(crate) fn candidate(line: &str) -> Option<SocketAddrV4> {
    let mut fields = line.strip_prefix("a=candidate:")?.split_ascii_whitespace();
    fields.next()?;
    if fields.next()? != "1" || !fields.next()?.eq_ignore_ascii_case("udp") {
        return None;
    }
    fields.next()?;
    Some(SocketAddrV4::new(
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
    ))
}

pub(crate) fn public(addr: SocketAddrV4) -> bool {
    let ip = addr.ip();
    let [a, b, _, _] = ip.octets();
    addr.port() != 0
        && !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_documentation()
        && a != 0
        && a < 224
        && !(a == 100 && (64..=127).contains(&b))
        && !(a == 198 && (18..=19).contains(&b))
}

pub(crate) fn rewrite(
    sdp: &str,
    routes: &HashMap<SocketAddrV4, SocketAddrV4>,
    outbound: bool,
) -> String {
    let mut out = String::new();
    for line in sdp.lines() {
        if line.starts_with("a=candidate:") {
            let Some(addr) = candidate(line).and_then(|a| routes.get(&a)) else {
                continue;
            };
            let kind = if outbound {
                "srflx raddr 0.0.0.0 rport 0"
            } else {
                "host"
            };
            // Preserve the server's candidate ordering across the loopback
            // translation. Local ephemeral ports are not remote priorities.
            let priority = if outbound {
                1694498815
            } else {
                let Some(value) = line
                    .split_ascii_whitespace()
                    .nth(3)
                    .and_then(|n| n.parse::<u32>().ok())
                else {
                    continue;
                };
                value
            };
            out.push_str(&format!(
                "a=candidate:{} 1 udp {priority} {} {} typ {kind}",
                addr.port(),
                addr.ip(),
                addr.port()
            ));
        } else if !line.starts_with("a=remote-candidates:") {
            out.push_str(line);
        } else {
            continue;
        }
        out.push_str("\r\n");
    }
    out
}

struct Association {
    control: TcpStream,
    udp: Arc<UdpSocket>,
}
impl Association {
    async fn open(proxy: SocketAddrV4) -> Result<Self> {
        ensure!(proxy.ip().is_loopback(), "UDP proxy must be local");
        let mut control = TcpStream::connect(proxy)
            .await
            .context("connect to local SOCKS5 proxy")?;
        control.write_all(&[5, 1, 0]).await?;
        let mut method = [0; 2];
        control.read_exact(&mut method).await?;
        ensure!(method == [5, 0], "expected a no-auth SOCKS5 listener");
        control.write_all(&[5, 3, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        let mut reply = [0; 10];
        control.read_exact(&mut reply).await?;
        ensure!(reply[..4] == [5, 0, 0, 1], "SOCKS5 UDP associate failed");
        let port = u16::from_be_bytes([reply[8], reply[9]]);
        // Never allow the proxy response to redirect UDP off the host.
        let udp = UdpSocket::bind((LOCAL, 0)).await?;
        udp.connect((*proxy.ip(), port)).await?;
        Ok(Self {
            control,
            udp: Arc::new(udp),
        })
    }

    async fn mapped(&self, stun: Option<SocketAddrV4>) -> Result<SocketAddrV4> {
        let mut packet = match stun {
            Some(addr) => {
                ensure!(public(addr), "expected a public STUN server");
                header(addr).to_vec()
            }
            None => {
                let host = b"stun.l.google.com";
                let mut pkt = vec![0, 0, 0, 3, host.len() as u8];
                pkt.extend(host);
                pkt.extend(19302_u16.to_be_bytes());
                pkt
            }
        };
        let mut request = Message::new();
        request.build(&[Box::new(TransactionId::new()), Box::new(BINDING_REQUEST)])?;
        packet.extend(&request.raw);
        let mut buf = [0; 2048];
        for _ in 0..2 {
            self.udp.send(&packet).await?;
            let Ok(n) = timeout(Duration::from_secs(2), self.udp.recv(&mut buf)).await else {
                continue;
            };
            let pkt = &buf[..n?];
            let Some(from) = source(pkt) else { continue };
            if stun.is_some_and(|a| a != from) {
                continue;
            }
            let mut reply = Message::new();
            reply.unmarshal_binary(&pkt[PREFIX..])?;
            ensure!(
                reply.typ == BINDING_SUCCESS && request.transaction_id == reply.transaction_id,
                "invalid STUN reply"
            );
            let mut mapped = XorMappedAddress::default();
            mapped.get_from(&reply)?;
            let IpAddr::V4(ip) = mapped.ip else {
                bail!("expected IPv4 STUN mapping")
            };
            let addr = SocketAddrV4::new(ip, mapped.port);
            ensure!(public(addr), "no public UDP mapping from proxy");
            return Ok(addr);
        }
        bail!(
            "STUN through SOCKS5 timed out. Check proxy UDP and DNS or set KMSCUA_SKYDIVE_STUN to an IPv4 socket address"
        )
    }
}

// Classify only the public record headers. No addresses, payloads or
// transaction IDs are logged. Counts are per datagram, not per record.
#[derive(Default)]
struct Counts {
    total: AtomicUsize,
    stun: AtomicUsize,
    handshake: AtomicUsize,
    application: AtomicUsize,
    largest: AtomicUsize,
}

impl Counts {
    fn observe(&self, data: &[u8]) {
        self.total.fetch_add(1, Relaxed);
        self.largest.fetch_max(data.len(), Relaxed);
        let counter = match data.first() {
            Some(0..=3) if rtc::stun::message::is_stun_message(data) => &self.stun,
            Some(20..=22) => &self.handshake,
            Some(23) => &self.application,
            _ => return,
        };
        counter.fetch_add(1, Relaxed);
    }
}

impl std::fmt::Display for Counts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} total, {} STUN, {} DTLS control, {} DTLS data, max {} bytes",
            self.total.load(Relaxed),
            self.stun.load(Relaxed),
            self.handshake.load(Relaxed),
            self.application.load(Relaxed),
            self.largest.load(Relaxed)
        )
    }
}

pub struct Relay {
    association: Association,
    local: SocketAddrV4,
    tasks: JoinSet<Result<()>>,
    sent: Arc<Counts>,
    received: Arc<Counts>,
    ignored: Arc<AtomicUsize>,
}

impl Relay {
    pub async fn start(
        proxy: SocketAddrV4,
        stun: Option<SocketAddrV4>,
        offer: &str,
    ) -> Result<(Self, String)> {
        let mut candidates = offer.lines().filter_map(candidate);
        let local = candidates.next().context("no local ICE candidate")?;
        ensure!(
            *local.ip() == LOCAL && candidates.all(|a| a == local),
            "expected one bundled loopback transport"
        );
        let association = timeout(Duration::from_secs(4), Association::open(proxy))
            .await
            .context("SOCKS5 handshake timed out")??;
        let mapped = association.mapped(stun).await?;
        let offer = rewrite(offer, &HashMap::from([(local, mapped)]), true);
        check_offer(&offer, mapped)?;
        eprintln!("SOCKS5 UDP association and STUN mapping ready.");
        Ok((
            Self {
                association,
                local,
                tasks: JoinSet::new(),
                sent: Arc::default(),
                received: Arc::default(),
                ignored: Arc::default(),
            },
            offer,
        ))
    }

    pub async fn route(&mut self, answer: &str) -> Result<String> {
        let mut routes = HashMap::new();
        let mut sockets = HashMap::new();
        for addr in answer.lines().filter_map(candidate).filter(|a| public(*a)) {
            if routes.contains_key(&addr) {
                continue;
            }
            ensure!(routes.len() < 16, "too many remote ICE candidates");
            let socket = Arc::new(UdpSocket::bind((LOCAL, 0)).await?);
            socket.connect(self.local).await?;
            routes.insert(addr, SocketAddrV4::new(LOCAL, socket.local_addr()?.port()));
            sockets.insert(addr, Arc::clone(&socket));
            let udp = Arc::clone(&self.association.udp);
            let sent = Arc::clone(&self.sent);
            self.tasks.spawn(async move {
                let mut pkt = vec![0; 65536];
                pkt[..PREFIX].copy_from_slice(&header(addr));
                loop {
                    let n = socket.recv(&mut pkt[PREFIX..]).await?;
                    udp.send(&pkt[..PREFIX + n]).await?;
                    sent.observe(&pkt[PREFIX..PREFIX + n]);
                }
            });
        }
        ensure!(
            !routes.is_empty(),
            "no public UDP/IPv4 candidates in WebRTC answer"
        );
        eprintln!(
            "Routing {} WebRTC destination(s) through SOCKS5.",
            routes.len()
        );
        let udp = Arc::clone(&self.association.udp);
        let received = Arc::clone(&self.received);
        let ignored = Arc::clone(&self.ignored);
        self.tasks.spawn(async move {
            let mut pkt = vec![0; 65536];
            loop {
                let n = udp.recv(&mut pkt).await?;
                if let Some(socket) = source(&pkt[..n]).and_then(|a| sockets.get(&a)) {
                    socket.send(&pkt[PREFIX..n]).await?;
                    received.observe(&pkt[PREFIX..n]);
                } else {
                    ignored.fetch_add(1, Relaxed);
                }
            }
        });
        Ok(rewrite(answer, &routes, false))
    }

    pub async fn failure(&mut self) -> Result<()> {
        tokio::select! {
            _ = self.association.control.read_u8() => bail!("SOCKS5 control connection closed"),
            task = self.tasks.join_next() => {
                task.context("relay stopped")???;
                bail!("UDP forwarding stopped")
            }
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        if self.sent.total.load(Relaxed) != 0 {
            eprintln!("WebRTC sent {}.", self.sent);
            eprintln!(
                "WebRTC received {}. Ignored {} unmatched datagrams.",
                self.received,
                self.ignored.load(Relaxed)
            );
        }
    }
}

pub fn proxy() -> Result<SocketAddrV4> {
    let addr = std::env::var("KMSCUA_SKYDIVE_PROXY")
        .context("set KMSCUA_SKYDIVE_PROXY to a local mixed HTTP/SOCKS5 listener")?
        .parse::<SocketAddrV4>()
        .context("expected IPv4:port")?;
    ensure!(
        addr.ip().is_loopback() && addr.port() != 0,
        "proxy must be a local listener"
    );
    Ok(addr)
}

pub fn stun() -> Result<Option<SocketAddrV4>> {
    std::env::var("KMSCUA_SKYDIVE_STUN")
        .ok()
        .map(|s| s.parse::<SocketAddrV4>().context("expected STUN IPv4:port"))
        .transpose()
}

pub(crate) fn check_offer(sdp: &str, mapped: SocketAddrV4) -> Result<()> {
    for line in sdp.lines() {
        if line.starts_with("a=candidate:") {
            ensure!(candidate(line) == Some(mapped), "unexpected ICE candidate");
        }
        for word in line.split_ascii_whitespace() {
            if let Ok(ip) = word.parse::<IpAddr>() {
                ensure!(
                    ip.is_unspecified() || ip == IpAddr::V4(*mapped.ip()),
                    "unexpected IP in session offer"
                );
            }
            ensure!(
                !word.ends_with(".local"),
                "unexpected hostname in session offer"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::net::TcpListener;

    #[test]
    fn strips_host_candidates_and_refuses_stray_addresses() {
        let offer = "v=0\r\na=candidate:1 1 udp 1 127.0.0.1 9090 typ host\r\na=candidate:2 1 udp 1 192.168.1.2 5000 typ host\r\na=candidate:3 1 udp 1 device.local 5001 typ host\r\n";
        let local = SocketAddrV4::new(LOCAL, 9090);
        let mapped = "192.0.2.1:5000".parse().unwrap();
        let external = rewrite(offer, &HashMap::from([(local, mapped)]), true);
        check_offer(&external, mapped).unwrap();
        assert_eq!(
            external.lines().filter_map(candidate).collect::<Vec<_>>(),
            [mapped]
        );
        assert!(check_offer(&format!("{external}c=IN IP4 10.0.0.2\r\n"), mapped).is_err());
        assert!(!external.contains("typ host"));
        assert!(!public(local));
    }

    fn v4(addr: SocketAddr) -> SocketAddrV4 {
        let SocketAddr::V4(a) = addr else { panic!() };
        a
    }

    #[tokio::test]
    async fn proxy_roundtrip_on_loopback() -> Result<()> {
        timeout(Duration::from_secs(4), async {
            let listener = TcpListener::bind((LOCAL, 0)).await?;
            let proxy = v4(listener.local_addr()?);
            let udp = UdpSocket::bind((LOCAL, 0)).await?;
            // These public addresses appear only inside simulated packets.
            let dst: SocketAddrV4 = "1.1.1.1:4000".parse()?;
            let stun: SocketAddrV4 = "1.1.1.1:3478".parse()?;
            let server = tokio::spawn(async move {
                let (mut conn, _) = listener.accept().await?;
                let mut hello = [0; 3];
                conn.read_exact(&mut hello).await?;
                assert_eq!(hello, [5, 1, 0]);
                conn.write_all(&[5, 0]).await?;
                let mut req = [0; 10];
                conn.read_exact(&mut req).await?;
                assert_eq!(&req[..4], &[5, 3, 0, 1]);
                let mut reply = header(v4(udp.local_addr()?));
                reply[0] = 5;
                conn.write_all(&reply).await?;
                let mut buf = [0; 1024];
                let (n, client) = udp.recv_from(&mut buf).await?;
                assert_eq!(source(&buf[..n]), Some(stun));
                let mut m = Message::new();
                m.unmarshal_binary(&buf[PREFIX..n])?;
                let mut reply = Message::new();
                reply.build(&[
                    Box::new(m.transaction_id),
                    Box::new(BINDING_SUCCESS),
                    Box::new(XorMappedAddress {
                        ip: "1.1.1.2".parse()?,
                        port: 5000,
                    }),
                ])?;
                udp.send_to(&[header(stun).as_slice(), &reply.raw].concat(), client)
                    .await?;
                let (n, from) = udp.recv_from(&mut buf).await?;
                assert_eq!(from, client);
                assert_eq!(source(&buf[..n]), Some(dst));
                assert_eq!(&buf[PREFIX..n], b"hello");
                udp.send_to(&[header(stun).as_slice(), b"ignore"].concat(), client)
                    .await?;
                udp.send_to(&[header(dst).as_slice(), b"reply"].concat(), client)
                    .await?;
                Ok::<_, anyhow::Error>(())
            });
            let local = UdpSocket::bind((LOCAL, 0)).await?;
            let offer = format!(
                "a=candidate:1 1 udp 1 127.0.0.1 {} typ host\r\n",
                local.local_addr()?.port()
            );
            let (mut relay, offer) = Relay::start(proxy, Some(stun), &offer).await?;
            assert!(!offer.contains("127.0.0.1"));
            let answer = relay
                .route("a=candidate:2 1 udp 1 1.1.1.1 4000 typ host\r\n")
                .await?;
            assert_eq!(answer.split_whitespace().nth(3), Some("1"));
            let remote = candidate(&answer).unwrap();
            assert!(remote.ip().is_loopback());
            local.send_to(b"hello", remote).await?;
            let mut buf = [0; 256];
            let (n, from) = local.recv_from(&mut buf).await?;
            assert_eq!(v4(from), remote);
            assert_eq!(&buf[..n], b"reply");
            server.await??;
            assert_eq!(relay.ignored.load(Relaxed), 1);
            assert_eq!(relay.received.total.load(Relaxed), 1);
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }
}

#[cfg(test)]
mod latency;
