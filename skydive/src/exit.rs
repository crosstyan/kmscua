//! Only the dedicated exit build binds a public socket. Verify the SDP
//! independently here, before loading credentials or contacting signaling.
use crate::relay;
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddrV4},
};
use tokio::process::Command;

pub struct Exit {
    alias: String,
    proxy: SocketAddrV4,
    pin: Ipv4Addr,
    stun: SocketAddrV4,
}

impl Exit {
    pub fn load(alias: &str) -> Result<Self> {
        let proxy = std::env::var("KMSCUA_SKYDIVE_SSH_PROXY")
            .context("set KMSCUA_SKYDIVE_SSH_PROXY to the loopback SOCKS5 listener for SSH")?
            .parse()
            .context("expected SSH proxy IPv4:port")?;
        let pin = std::env::var("KMSCUA_SKYDIVE_EXIT_IP")
            .context("set KMSCUA_SKYDIVE_EXIT_IP to the trusted exit IPv4")?
            .parse()
            .context("expected an IPv4 exit pin")?;
        let stun = relay::stun()?.context("set KMSCUA_SKYDIVE_STUN to a public IPv4:port")?;
        Self::new(alias, proxy, pin, stun)
    }

    fn new(alias: &str, proxy: SocketAddrV4, pin: Ipv4Addr, stun: SocketAddrV4) -> Result<Self> {
        ensure!(
            !alias.is_empty()
                && alias.len() <= 128
                && !alias.starts_with('-')
                && alias
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_')),
            "expected an SSH host alias"
        );
        ensure!(
            proxy.ip().is_loopback() && proxy.port() != 0,
            "expected loopback SSH proxy"
        );
        ensure!(
            relay::public(SocketAddrV4::new(pin, 1)) && relay::public(stun),
            "invalid exit or STUN address"
        );
        Ok(Self {
            alias: alias.into(),
            proxy,
            pin,
            stun,
        })
    }

    pub fn launcher(&self) -> Result<Command> {
        let mut cmd = Command::new(std::env::current_exe()?.with_file_name("cua-pion-ssh"));
        cmd.arg(&self.alias)
            .arg(self.proxy.to_string())
            .arg(self.pin.to_string())
            .arg(self.stun.to_string());
        Ok(cmd)
    }

    pub fn offer(&self, sdp: &str) -> Result<String> {
        let mapped = sdp
            .lines()
            .find_map(relay::candidate)
            .context("missing exit candidate")?;
        ensure!(
            mapped.ip() == &self.pin && relay::public(mapped),
            "exit mapping does not match pin"
        );
        for line in sdp.lines().filter(|l| l.starts_with("a=candidate:")) {
            let f: Vec<_> = line.split_ascii_whitespace().collect();
            // Pion can emit component 2 even with RTCP multiplexing.
            ensure!(
                f.len() >= 8
                    && matches!(f[1], "1" | "2")
                    && f[2].eq_ignore_ascii_case("udp")
                    && f[4].parse::<Ipv4Addr>().ok() == Some(self.pin)
                    && f[5].parse::<u16>().ok() == Some(mapped.port()),
                "unexpected exit candidate"
            );
        }
        let offer = relay::rewrite(sdp, &HashMap::from([(mapped, mapped)]), true);
        relay::check_offer(&offer, mapped)?;
        Ok(offer)
    }

    pub fn answer(sdp: &str) -> Result<String> {
        let routes: HashMap<_, _> = sdp
            .lines()
            .filter_map(relay::candidate)
            .filter(|a| relay::public(*a))
            .map(|a| (a, a))
            .collect();
        ensure!(
            (1..=16).contains(&routes.len()),
            "unexpected public candidate count"
        );
        let answer = relay::rewrite(sdp, &routes, false);
        ensure!(
            answer.lines().any(|l| relay::candidate(l).is_some()),
            "missing UDP answer"
        );
        Ok(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn example(alias: &str, proxy: &str) -> Result<Exit> {
        Exit::new(
            alias,
            proxy.parse()?,
            "1.1.1.1".parse()?,
            "8.8.8.8:3478".parse()?,
        )
    }
    #[test]
    fn only_explicit_pinned_exit() {
        for alias in ["", "-o", "host/name", "a b", "a;b"] {
            assert!(example(alias, "127.0.0.1:1080").is_err())
        }
        assert!(example("host", "1.1.1.1:1080").is_err());
        let exit = example("host", "127.0.0.1:1080").unwrap();
        let offer = "a=candidate:1 1 udp 100 1.1.1.1 1000 typ host\r\n";
        let rtcp = offer.replace("1 1 udp", "1 2 udp");
        let wire = exit.offer(&format!("{offer}{rtcp}")).unwrap();
        assert_eq!(wire.lines().count(), 1);
        assert!(wire.contains("typ srflx"));
        for addr in ["127.0.0.1", "8.8.8.8", "192.168.1.8", "foo.local"] {
            assert!(exit.offer(&offer.replace("1.1.1.1", addr)).is_err());
        }
        assert!(
            exit.offer(&format!("{offer}c=IN IP4 10.0.0.2\r\n"))
                .is_err()
        );
        assert!(Exit::answer(&offer.replace("1.1.1.1", "127.0.0.1")).is_err());
    }
}
