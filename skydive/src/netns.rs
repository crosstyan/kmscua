//! Fail-closed Cage L3 network namespace TUN validation.
//! Refuses physical interfaces, missing or secondary default routes,
//! and routes that bypass the named TUN device.
use anyhow::{Context, Result, bail, ensure};
use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{process::Command, time::timeout};

const ARPHRD_NONE: u32 = 65534;
const IFF_TAP: u32 = 0x0002;
const SYSFS_NET: &str = "/sys/class/net";
const IP_CANDIDATES: &[&str] = &["/usr/bin/ip", "/usr/sbin/ip", "/sbin/ip", "/bin/ip"];

pub(crate) fn validate_iface_name(iface: &str) -> Result<()> {
    ensure!(
        (1..=15).contains(&iface.len())
            && iface != "."
            && iface != ".."
            && !iface.starts_with('-')
            && iface
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')),
        "invalid TUN interface name"
    );
    Ok(())
}

pub(crate) fn verify_tun_sysfs(sysfs_net_root: &Path, iface: &str) -> Result<()> {
    validate_iface_name(iface)?;
    let iface_dir = sysfs_net_root.join(iface);
    ensure!(
        iface_dir.is_dir(),
        "network interface {iface} does not exist in this namespace"
    );
    ensure!(
        !iface_dir.join("device").exists(),
        "refusing physical hardware interface {iface} for --netns-tun"
    );
    let raw_type = std::fs::read_to_string(iface_dir.join("type"))
        .with_context(|| format!("read sysfs interface type for {iface}"))?;
    let iface_type: u32 = raw_type
        .trim()
        .parse()
        .with_context(|| format!("invalid sysfs interface type for {iface}"))?;
    ensure!(
        iface_type == ARPHRD_NONE,
        "refusing non-TUN interface {iface} (sysfs type {iface_type}, expected {ARPHRD_NONE})"
    );
    let tun_flags_path = iface_dir.join("tun_flags");
    if tun_flags_path.exists() {
        let raw_flags = std::fs::read_to_string(&tun_flags_path)
            .with_context(|| format!("read sysfs tun_flags for {iface}"))?;
        let trimmed = raw_flags.trim();
        let flags = if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            u32::from_str_radix(hex, 16)
        } else {
            trimmed.parse::<u32>()
        }
        .with_context(|| format!("invalid sysfs tun_flags for {iface}"))?;
        ensure!(
            (flags & IFF_TAP) == 0,
            "refusing L2 TAP interface {iface} for --netns-tun"
        );
    }
    Ok(())
}

pub(crate) fn verify_default_route_output(output: &str, iface: &str) -> Result<()> {
    validate_iface_name(iface)?;
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    ensure!(!lines.is_empty(), "no default IPv4 route found");
    ensure!(
        lines.len() == 1,
        "multiple default IPv4 routes present; refusing --netns-tun"
    );
    let line = lines[0];
    let exact = format!("default dev {iface}");
    let with_space = format!("default dev {iface} ");
    ensure!(
        line == exact || line.starts_with(&with_space),
        "default IPv4 route does not exclusively target dev {iface}"
    );
    let mut tokens = line.split_ascii_whitespace();
    while let Some(tok) = tokens.next() {
        if tok == "dev" {
            ensure!(
                tokens.next() == Some(iface),
                "default IPv4 route references another interface"
            );
        }
    }
    Ok(())
}

pub(crate) fn parse_global_ipv4(output: &str, iface: &str) -> Result<Ipv4Addr> {
    validate_iface_name(iface)?;
    for line in output.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let tokens: Vec<&str> = line.split_ascii_whitespace().collect();
        if tokens.len() < 4 || tokens[1] != iface {
            continue;
        }
        let has_global_scope = tokens
            .windows(2)
            .any(|pair| pair[0] == "scope" && pair[1] == "global");
        if !has_global_scope {
            continue;
        }
        let Some(inet_pos) = tokens.iter().position(|&t| t == "inet") else {
            continue;
        };
        let Some(addr_token) = tokens.get(inet_pos + 1) else {
            continue;
        };
        let ip_str = match addr_token.split_once('/') {
            Some((ip_part, prefix_part)) => {
                let prefix: u8 = prefix_part
                    .parse()
                    .with_context(|| format!("invalid IPv4 prefix on {iface}"))?;
                ensure!(prefix <= 32, "invalid IPv4 prefix length on {iface}");
                ip_part
            }
            None => addr_token,
        };
        let ip: Ipv4Addr = ip_str
            .parse()
            .with_context(|| format!("invalid IPv4 address on {iface}"))?;
        if ip.is_loopback()
            || ip.is_unspecified()
            || ip.is_link_local()
            || ip.is_multicast()
            || ip.is_broadcast()
        {
            continue;
        }
        return Ok(ip);
    }
    bail!("no global IPv4 address assigned to {iface}")
}

pub(crate) fn verify_route_get_output(output: &str, dest: Ipv4Addr, iface: &str) -> Result<()> {
    validate_iface_name(iface)?;
    let first = output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .context("empty ip route get output")?;
    let mut tokens = first.split_ascii_whitespace();
    let expected_dest = dest.to_string();
    ensure!(
        tokens.next() == Some(expected_dest.as_str()),
        "route for destination is not a direct unicast route via {iface}"
    );
    let mut saw_dev = false;
    while let Some(tok) = tokens.next() {
        if tok == "dev" {
            ensure!(
                tokens.next() == Some(iface),
                "route for destination does not egress via {iface}"
            );
            saw_dev = true;
        }
    }
    ensure!(
        saw_dev,
        "route for destination did not specify egress device {iface}"
    );
    Ok(())
}

fn ip_program() -> PathBuf {
    for candidate in IP_CANDIDATES {
        let path = Path::new(candidate);
        if path.is_file() {
            return path.to_path_buf();
        }
    }
    PathBuf::from("ip")
}

async fn run_ip(args: &[&str]) -> Result<String> {
    let output = timeout(
        Duration::from_secs(3),
        Command::new(ip_program())
            .args(args)
            .env_clear()
            .env("LC_ALL", "C")
            .output(),
    )
    .await
    .context("ip command timed out")?
    .context("execute iproute2 ip command")?;
    ensure!(
        output.status.success(),
        "ip command failed ({})",
        args.join(" ")
    );
    String::from_utf8(output.stdout).context("non-UTF-8 output from ip command")
}

pub(crate) async fn verify_route_get(iface: &str, dest: Ipv4Addr) -> Result<()> {
    validate_iface_name(iface)?;
    let dest_str = dest.to_string();
    let stdout = run_ip(&["-4", "route", "get", &dest_str]).await?;
    verify_route_get_output(&stdout, dest, iface)
}

pub(crate) async fn validate_tun_egress(iface: &str, stun_ip: Ipv4Addr) -> Result<Ipv4Addr> {
    validate_iface_name(iface)?;
    verify_tun_sysfs(Path::new(SYSFS_NET), iface)?;
    let default_route = run_ip(&["-4", "route", "show", "default"]).await?;
    verify_default_route_output(&default_route, iface)?;
    let addr_output = run_ip(&["-4", "-o", "addr", "show", "dev", iface, "scope", "global"]).await?;
    let iface_ip = parse_global_ipv4(&addr_output, iface)?;
    verify_route_get(iface, stun_ip).await?;
    Ok(iface_ip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_sysfs_dir(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cua-skydive-netns-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validates_interface_names_strictly() {
        for ok in ["tun0", "tun-cagel3", "wg_0.1", "a", "123456789012345"] {
            validate_iface_name(ok).unwrap_or_else(|e| panic!("expected {ok} to pass: {e}"));
        }
        for bad in [
            "",
            ".",
            "..",
            "-tun0",
            "1234567890123456",
            "tun/0",
            "../eth0",
            "tun 0",
            "tun0;id",
            "tun0\n",
        ] {
            assert!(
                validate_iface_name(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn sysfs_guard_rejects_physical_loopback_and_tap_interfaces() {
        let root = temp_sysfs_dir("sysfs");

        // Valid kernel TUN (ARPHRD_NONE + IFF_TUN flags)
        let tun0 = root.join("tun0");
        std::fs::create_dir_all(&tun0).unwrap();
        std::fs::write(tun0.join("type"), "65534\n").unwrap();
        std::fs::write(tun0.join("tun_flags"), "0x1001\n").unwrap();
        verify_tun_sysfs(&root, "tun0").unwrap();

        // Valid L3 tunnel without tun_flags (e.g. WireGuard, ARPHRD_NONE)
        let wg0 = root.join("wg0");
        std::fs::create_dir_all(&wg0).unwrap();
        std::fs::write(wg0.join("type"), "65534\n").unwrap();
        verify_tun_sysfs(&root, "wg0").unwrap();

        // Physical Ethernet / Wi-Fi (ARPHRD_ETHER = 1)
        let eth0 = root.join("eth0");
        std::fs::create_dir_all(&eth0).unwrap();
        std::fs::write(eth0.join("type"), "1\n").unwrap();
        assert!(verify_tun_sysfs(&root, "eth0").is_err());

        // Loopback (ARPHRD_LOOPBACK = 772)
        let lo = root.join("lo");
        std::fs::create_dir_all(&lo).unwrap();
        std::fs::write(lo.join("type"), "772\n").unwrap();
        assert!(verify_tun_sysfs(&root, "lo").is_err());

        // L2 TAP device (type=1, tun_flags=0x1002)
        let tap0 = root.join("tap0");
        std::fs::create_dir_all(&tap0).unwrap();
        std::fs::write(tap0.join("type"), "1\n").unwrap();
        std::fs::write(tap0.join("tun_flags"), "0x1002\n").unwrap();
        assert!(verify_tun_sysfs(&root, "tap0").is_err());

        // Hardware PCI/USB device even if type were spoofed
        let hw = root.join("hw0");
        std::fs::create_dir_all(hw.join("device")).unwrap();
        std::fs::write(hw.join("type"), "65534\n").unwrap();
        assert!(verify_tun_sysfs(&root, "hw0").is_err());

        // Missing interface
        assert!(verify_tun_sysfs(&root, "missing0").is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn default_route_parser_rejects_physical_and_multi_default_tables() {
        verify_default_route_output("default dev tun0 scope link \n", "tun0").unwrap();
        verify_default_route_output("default dev tun0\n", "tun0").unwrap();

        for bad in [
            "",
            "\n  \n",
            "default via 192.168.1.1 dev eth0 proto dhcp metric 100\n",
            "default dev eth0 scope link\n",
            "default dev tun01 scope link\n",
            "default via 10.254.11.1 dev tun0\n",
            "default dev tun0 scope link\ndefault via 192.168.1.1 dev eth0 metric 100\n",
            "default dev tun0 metric 10\ndefault dev tun1 metric 20\n",
            "default\n\tnexthop dev tun0 weight 1\n\tnexthop dev eth0 weight 1\n",
        ] {
            assert!(
                verify_default_route_output(bad, "tun0").is_err(),
                "expected route output to be rejected: {bad:?}"
            );
        }
    }

    #[test]
    fn parses_cidr_and_p2p_global_ipv4_addresses() {
        let cidr = "2: tun0    inet 10.254.11.2/30 scope global tun0\\       valid_lft forever preferred_lft forever\n";
        assert_eq!(
            parse_global_ipv4(cidr, "tun0").unwrap(),
            Ipv4Addr::new(10, 254, 11, 2)
        );

        let p2p = "2: tun0    inet 10.8.0.6 peer 10.8.0.5/32 scope global tun0\\       valid_lft forever preferred_lft forever\n";
        assert_eq!(
            parse_global_ipv4(p2p, "tun0").unwrap(),
            Ipv4Addr::new(10, 8, 0, 6)
        );

        for bad in [
            "",
            "1: lo    inet 127.0.0.1/8 scope host lo\\\n",
            "2: eth0    inet 192.168.1.50/24 scope global eth0\\\n",
            "2: tun0    inet 169.254.1.2/16 scope link tun0\\\n",
            "2: tun0    inet 127.0.0.2/8 scope global tun0\\\n",
        ] {
            assert!(
                parse_global_ipv4(bad, "tun0").is_err(),
                "expected addr output to be rejected: {bad:?}"
            );
        }
    }

    #[test]
    fn route_get_parser_enforces_tun_egress() {
        let dest = Ipv4Addr::new(74, 125, 250, 129);
        verify_route_get_output(
            "74.125.250.129 dev tun0 src 10.254.11.2 uid 1000 \n    cache \n",
            dest,
            "tun0",
        )
        .unwrap();
        verify_route_get_output(
            "74.125.250.129 via 10.254.11.1 dev tun0 src 10.254.11.2 uid 1000 \n",
            dest,
            "tun0",
        )
        .unwrap();

        for bad in [
            "",
            "74.125.250.129 via 192.168.1.1 dev eth0 src 192.168.1.50 uid 1000\n",
            "74.125.250.129 dev tun01 src 10.254.11.2 uid 1000\n",
            "local 74.125.250.129 dev tun0 table local src 74.125.250.129\n",
            "unreachable 74.125.250.129 dev tun0\n",
        ] {
            assert!(
                verify_route_get_output(bad, dest, "tun0").is_err(),
                "expected route-get output to be rejected: {bad:?}"
            );
        }
    }
}
