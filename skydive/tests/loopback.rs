//! Exercise the helper as a separate process, without a home directory,
//! desktop capture, or credentials. The answerer validates the failed click.
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
};

#[test]
fn preview_rejects_a_gesture_over_webrtc() -> std::io::Result<()> {
    preview(&[], "Loopback preview connected")
}

#[test]
#[ignore = "build cua-pion beside the debug helper first"]
fn pion_streams_video_and_rejects_a_gesture() -> std::io::Result<()> {
    preview(&["--pion-preview"], "Pion confirmed session.created")
}

fn preview(args: &[&str], connected: &str) -> std::io::Result<()> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cua-skydive"))
        .args(args)
        .env_clear()
        .args([
            "--width",
            "320",
            "--height",
            "180",
            "--fps",
            "8",
            "--seconds",
            "5",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut feed = child.stdin.take().unwrap();
    let mut requests = child.stdout.take().unwrap();
    let prompt = b"describe";
    feed.write_all(&(prompt.len() as u32).to_le_bytes())?;
    feed.write_all(prompt)?;
    let pixels = vec![255; 320 * 180 * 4];
    let mut credit = [0];
    let mut frames = 0;
    while requests.read(&mut credit)? != 0 {
        assert_eq!(credit, *b"F");
        feed.write_all(&pixels)?;
        frames += 1;
    }
    drop(feed);
    let result = child.wait_with_output()?;
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{log}");
    assert!(frames >= 3);
    assert!(log.contains(connected), "{log}");
    assert!(log.contains("Preview only  Click"), "{log}");
    assert!(
        log.contains("commands previewed = 1, no input injected"),
        "{log}"
    );
    Ok(())
}

#[test]
fn proxy_required_even_when_https_proxy_is_set() -> std::io::Result<()> {
    for proxy in [None, Some("192.0.2.1:8000")] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cua-skydive"));
        cmd.env_clear()
            .arg("--check-proxy")
            .env("HTTPS_PROXY", "http://127.0.0.1:1");
        if let Some(addr) = proxy {
            cmd.env("KMSCUA_SKYDIVE_PROXY", addr);
        }
        let output = cmd.output()?;
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(log.contains("local"), "{log}");
        assert!(output.stdout.is_empty());
    }
    Ok(())
}

#[test]
fn pion_refuses_live_preview_without_setup_flag() -> std::io::Result<()> {
    let result = Command::new(env!("CARGO_BIN_EXE_cua-skydive"))
        .env_clear()
        .args(["--pion", "--connect"])
        .output()?;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("setup-only"));
    Ok(())
}

#[test]
#[ignore = "build cua-pion beside the debug helper first"]
fn pion_confirms_a_rust_session_without_media() -> std::io::Result<()> {
    let result = Command::new(env!("CARGO_BIN_EXE_cua-skydive"))
        .env_clear()
        .arg("--pion")
        .output()?;
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{log}");
    assert!(result.stdout.is_empty());
    assert!(log.contains("Pion DTLS connected"), "{log}");
    assert!(log.contains("Pion confirmed session.created"), "{log}");
    Ok(())
}

#[test]
fn managed_followup_survives_pause_and_closes_on_deadline() -> std::io::Result<()> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cua-skydive"))
        .env_clear()
        .args([
            "--managed",
            "--interactive",
            "--width",
            "320",
            "--height",
            "180",
            "--fps",
            "8",
            "--seconds",
            "2",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    input.write_all(b"\x02\0\0\0go")?;
    let mut n = 0;
    let mut labels = vec![];
    let mut tag = [0];
    let image = vec![123; 320 * 180 * 4];
    while output.read(&mut tag)? != 0 {
        match tag[0] {
            b'F' => {
                n += 1;
                match n {
                    1..=3 => input.write_all(b"V\x01\0\0\0\0\0\0\0")?,
                    4..=5 => {
                        input.write_all(b"P")?;
                        continue;
                    }
                    6 => input.write_all(b"T\x03\0\0\0\0\0\0\0\x04\0\0\0next")?,
                    _ => input.write_all(b"V\x03\0\0\0\0\0\0\0")?,
                }
                input.write_all(&image)?;
            }
            b'D' => {
                let mut generation = [0; 8];
                let mut len = [0; 4];
                output.read_exact(&mut generation)?;
                output.read_exact(&mut len)?;
                let mut data = vec![0; u32::from_le_bytes(len) as usize];
                output.read_exact(&mut data)?;
                let shape: serde_json::Value = serde_json::from_slice(&data)?;
                assert_eq!(shape["type"], "label");
                labels.push(u64::from_le_bytes(generation));
                input.write_all(&[1])?;
            }
            _ => panic!("unexpected request"),
        }
    }
    let result = child.wait_with_output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(labels, vec![1, 3]);
    Ok(())
}

#[test]
fn netns_tun_rejects_non_tun_and_invalid_iface_via_cli_and_env() -> std::io::Result<()> {
    // Reject loopback interface via CLI flag before binding any external socket.
    let output = Command::new(env!("CARGO_BIN_EXE_cua-skydive"))
        .env_clear()
        .env("KMSCUA_SKYDIVE_STUN", "1.1.1.1:3478")
        .args(["--netns-tun", "lo", "--check-proxy"])
        .output()?;
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{log}");
    assert!(log.contains("non-TUN") || log.contains("65534"), "{log}");
    assert!(output.stdout.is_empty());

    // Reject invalid interface name supplied via KMSCUA_SKYDIVE_TUN env var.
    let output = Command::new(env!("CARGO_BIN_EXE_cua-skydive"))
        .env_clear()
        .env("KMSCUA_SKYDIVE_TUN", "../eth0")
        .env("KMSCUA_SKYDIVE_STUN", "1.1.1.1:3478")
        .arg("--check-proxy")
        .output()?;
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{log}");
    assert!(log.contains("invalid TUN interface name"), "{log}");

    // Reject mutual exclusion with --exit even when set via env var.
    let output = Command::new(env!("CARGO_BIN_EXE_cua-skydive"))
        .env_clear()
        .env("KMSCUA_SKYDIVE_TUN", "tun0")
        .args(["--exit", "ft", "--pion", "--check-proxy"])
        .output()?;
    assert!(!output.status.success());
    Ok(())
}
