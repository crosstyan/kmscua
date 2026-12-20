//! End-to-end loopback UDS daemon test for `cua skydive serve` / `send` /
//! `pause` / `resume` / `stop` / `status` / `shutdown` and `--idle-ttl`
//! auto-standby using the real `cua-skydive` WebRTC loopback helper.

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "kmscua-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct DaemonChild(Child);

impl Drop for DaemonChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn ensure_skydive_helper() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../skydive/Cargo.toml")
        .canonicalize()
        .unwrap();
    let status = Command::new("cargo")
        .args(["build", "--locked", "--manifest-path"])
        .arg(&manifest)
        .status()
        .expect("run cargo build for skydive helper");
    assert!(status.success(), "building skydive/cua-skydive failed");
    let libexec_dir = manifest.parent().unwrap().join("target/debug");
    assert!(
        libexec_dir.join("cua-skydive").is_file(),
        "cua-skydive binary missing in {}",
        libexec_dir.display()
    );
    libexec_dir
}

fn run_ctl(sock: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cua"))
        .env_clear()
        .arg("skydive")
        .args(args)
        .arg("--socket")
        .arg(sock)
        .output()
        .unwrap()
}

fn status_json(sock: &Path) -> Value {
    let out = run_ctl(sock, &["status", "--json"]);
    assert!(
        out.status.success(),
        "status failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn idle_standby_daemon_lifecycle_warm_reuse_pause_stop_idle_ttl_and_shutdown() {
    let libexec_dir = ensure_skydive_helper();
    let dir = TempDir::new("skydive-daemon");
    let sock = dir.0.join("skydive.sock");
    let stderr_path = dir.0.join("daemon.stderr");

    let mut daemon = DaemonChild(
        Command::new(env!("CARGO_BIN_EXE_cua"))
            .env_clear()
            .env("KMSCUA_LIBEXEC_DIR", &libexec_dir)
            .args([
                "skydive",
                "serve",
                "--synthetic",
                "--fps",
                "8",
                "--idle-ttl",
                "2",
                "--socket",
            ])
            .arg(&sock)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&stderr_path).unwrap())
            .spawn()
            .unwrap(),
    );

    // Wait for daemon socket to come online.
    let start_deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() {
        assert!(
            daemon.0.try_wait().unwrap().is_none(),
            "daemon exited early: {}",
            fs::read_to_string(&stderr_path).unwrap_or_default()
        );
        assert!(Instant::now() < start_deadline, "timed out waiting for socket");
        thread::sleep(Duration::from_millis(25));
    }

    // 1. Starts in 0-FPS standby with 0 sessions started.
    let st = status_json(&sock);
    assert_eq!(st["state"], "standby", "{st}");
    assert_eq!(st["sessions_started"], 0, "{st}");
    assert_eq!(st["source"], "synthetic", "{st}");
    assert_eq!(st["idle_ttl_secs"], 2, "{st}");

    // 2. First `send` wakes daemon into a warm running session.
    let out = run_ctl(&sock, &["send", "first"]);
    assert!(out.status.success(), "{out:?}");
    let st = status_json(&sock);
    assert_eq!(st["state"], "running", "{st}");
    assert_eq!(st["sessions_started"], 1, "{st}");
    assert_eq!(st["prompt"], "first", "{st}");

    // Let the loopback WebRTC handshake settle before sending follow-up.
    thread::sleep(Duration::from_millis(400));

    // 3. Second `send` reuses the SAME warm session (sessions_started stays 1!).
    let out = run_ctl(&sock, &["send", "second"]);
    assert!(out.status.success(), "{out:?}");
    let st = status_json(&sock);
    assert_eq!(st["state"], "running", "{st}");
    assert_eq!(st["sessions_started"], 1, "{st}");
    assert_eq!(st["prompt"], "second", "{st}");

    // 4. Pause -> status paused -> resume "third" -> running -> stop -> standby.
    let out = run_ctl(&sock, &["pause"]);
    assert!(out.status.success(), "{out:?}");
    let st = status_json(&sock);
    assert_eq!(st["state"], "paused", "{st}");

    let out = run_ctl(&sock, &["resume", "third"]);
    assert!(out.status.success(), "{out:?}");
    let st = status_json(&sock);
    assert_eq!(st["state"], "running", "{st}");
    assert_eq!(st["prompt"], "third", "{st}");

    let out = run_ctl(&sock, &["stop"]);
    assert!(out.status.success(), "{out:?}");
    let st = status_json(&sock);
    assert_eq!(st["state"], "standby", "{st}");
    assert!(st["prompt"].is_null(), "{st}");
    assert_eq!(st["sessions_started"], 1, "{st}");

    // 5. Wake again and verify automatic return to standby after --idle-ttl 2.
    let out = run_ctl(&sock, &["send", "idle test"]);
    assert!(out.status.success(), "{out:?}");
    let st = status_json(&sock);
    assert_eq!(st["state"], "running", "{st}");
    assert_eq!(st["sessions_started"], 2, "{st}");

    let idle_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let st = status_json(&sock);
        if st["state"] == "standby" {
            assert_eq!(st["sessions_started"], 2, "{st}");
            break;
        }
        assert!(
            Instant::now() < idle_deadline,
            "daemon did not return to standby after idle_ttl: {st}\nstderr={}",
            fs::read_to_string(&stderr_path).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(200));
    }

    // 6. Shutdown exits 0 cleanly and unlinks the socket file.
    let out = run_ctl(&sock, &["shutdown"]);
    assert!(out.status.success(), "{out:?}");
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < exit_deadline, "daemon did not exit on shutdown");
        thread::sleep(Duration::from_millis(25));
    };
    assert!(
        status.success(),
        "daemon exited with {status:?}: {}",
        fs::read_to_string(&stderr_path).unwrap_or_default()
    );
    assert!(!sock.exists(), "socket file should be removed after shutdown");
}
