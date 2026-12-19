//! Real cua → Go planner → loopback provider → cua, with a synthetic display.
//! Requires Go 1.22 or newer. No credentials, daemon or running desktop needed.

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("kmscua-{tag}-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn respond(mut socket: TcpStream, expected_size: (u32, u32), decision: Value) {
    let timeout = Some(Duration::from_secs(5));
    socket.set_read_timeout(timeout).unwrap();
    socket.set_write_timeout(timeout).unwrap();
    let mut reader = BufReader::new(&socket);
    let mut lines = reader.by_ref().lines().map(Result::unwrap);
    assert_eq!(lines.next().unwrap(), "POST /v1/chat/completions HTTP/1.1");
    let mut length = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        let (key, value) = line.split_once(':').unwrap();
        assert!(!key.eq_ignore_ascii_case("Authorization"));
        if key.eq_ignore_ascii_case("Content-Length") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let length = length.unwrap();
    assert!(length < 1 << 20);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let req: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(req["model"], "local");
    let content = &req["messages"][1]["content"];
    assert!(content[0]["text"].as_str().unwrap().contains("test goal"));
    let img = content[1]["image_url"]["url"].as_str().unwrap();
    let jpeg = STANDARD
        .decode(img.strip_prefix("data:image/jpeg;base64,").unwrap())
        .unwrap();
    let pixels = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
        .unwrap()
        .to_rgb8();
    assert_eq!(pixels.dimensions(), expected_size);
    // The red button is entirely inside the requested crop.
    let center = pixels.get_pixel(pixels.width() / 2, pixels.height() / 2);
    assert_eq!(center[0] > 200, expected_size == (320, 240));

    let reply = json!({"choices":[{"message":{"content":decision.to_string()}}]}).to_string();
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )
    .unwrap();
}

fn run(dir: &Path, flags: &[&str], responses: Vec<((u32, u32), Value)>) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    // An inherited pipe could keep the test blocked even after cua exits.
    let stdout = dir.join("stdout");
    let stderr = dir.join("stderr");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cua"));
    cmd.env_clear()
        .env("KMSCUA_SOCKET", dir.join("no-daemon"))
        .args(["live", "--worker"])
        .arg(dir.join("cua-planner"))
        .args(["--endpoint", &endpoint, "--model", "local", "--image"])
        .arg(dir.join("fixture.png"))
        .args(flags)
        .args(["--max-side", "640", "test goal"])
        .stdin(Stdio::null())
        .stdout(fs::File::create(&stdout).unwrap())
        .stderr(fs::File::create(&stderr).unwrap());
    let mut child = Process(cmd.spawn().unwrap());
    let mut responses = responses.into_iter();
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "cua live timed out");
        match listener.accept() {
            Ok((socket, _)) => {
                let (size, decision) = responses.next().expect("extra provider request");
                respond(socket, size, decision);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(e) => panic!("loopback accept failed: {e}"),
        }
    };
    let output = Output {
        status,
        stdout: fs::read(stdout).unwrap(),
        stderr: fs::read(stderr).unwrap(),
    };
    assert_eq!(responses.len(), 0, "missing provider request: {output:?}");
    output
}

#[test]
fn file_guidance_rejects_execution_before_opening_the_image_or_worker() {
    let dir = TempDir::new("image-only");
    for flag in ["--execute", "--stream"] {
        let output = run(&dir.0, &[flag], vec![]);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let message = String::from_utf8(output.stderr).unwrap();
        assert!(
            message.contains("--image") && message.contains(flag),
            "{message}"
        );
    }
}

#[test]
fn offline_planner_handles_image_coordinates_and_terminal_decisions() {
    let dir = TempDir::new("planner");
    let worker = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../worker")
        .canonicalize()
        .unwrap();
    let build = Command::new("go")
        .current_dir(worker)
        .env("CGO_ENABLED", "0")
        .env("GOTOOLCHAIN", "local")
        .env("GOWORK", "off")
        .env("GOPROXY", "off")
        .args(["build", "-o"])
        .arg(dir.0.join("cua-planner"))
        .arg(".")
        .spawn();
    if matches!(&build, Err(e) if e.kind() == ErrorKind::NotFound) {
        eprintln!("Go not installed, skipping cross-language planner test");
        return;
    }
    let mut build = Process(build.unwrap());
    let deadline = Instant::now() + Duration::from_secs(120);
    while build.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "go build timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(build.0.wait().unwrap().success());

    let pixels = image::RgbImage::from_fn(1280, 720, |x, y| {
        if (340..380).contains(&x) && (200..240).contains(&y) {
            image::Rgb([255, 0, 0])
        } else {
            image::Rgb([0, 0, 0])
        }
    });
    pixels.save(dir.0.join("fixture.png")).unwrap();
    let click = json!({"action":{"kind":"click","x":12,"y":34}});
    let inspect = json!({"inspect_roi":{"x":100,"y":50,"width":160,"height":120}});
    for (responses, expected) in [
        (vec![((640, 360), click.clone())], "(24, 68)"),
        (
            vec![((640, 360), inspect), ((320, 240), click)],
            "(212, 134)",
        ),
    ] {
        let output = run(&dir.0, &[], responses);
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("click") && text.contains(expected), "{text}");
    }

    for (decision, expected) in [
        (json!({"clarify_question":"Which field?"}), "Which field?"),
        (json!({"done":true,"summary":"All set"}), "All set"),
    ] {
        let output = run(&dir.0, &[], vec![((640, 360), decision)]);
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.contains(expected) && !text.contains("Suggested gesture"),
            "{text}"
        );
    }

    for (decision, expected) in [
        (json!({"refused":true,"summary":"Declined"}), "refused"),
        (json!({"action":{"kind":"click","x":640,"y":34}}), "outside"),
        (
            json!({"inspect_roi":{"x":635,"y":10,"width":6,"height":20}}),
            "outside",
        ),
    ] {
        let output = run(&dir.0, &[], vec![((640, 360), decision)]);
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected),
            "{output:?}"
        );
    }
}
