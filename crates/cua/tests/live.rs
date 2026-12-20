//! Real cua → Go planner/decider → loopback provider → cua, with synthetic
//! images and an in-process mock `private-desktop` Unix socket.
//! Requires Go 1.22 or newer. No credentials, daemon, or running desktop needed.

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use image::codecs::png::PngEncoder;
use image::ImageEncoder;
use serde_json::{json, Value};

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

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn build_planner(dest: &Path) -> bool {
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
        .arg(dest)
        .arg(".")
        .spawn();
    if matches!(&build, Err(e) if e.kind() == ErrorKind::NotFound) {
        eprintln!("Go not installed, skipping cross-language planner test");
        return false;
    }
    let mut build = Process(build.unwrap());
    let deadline = Instant::now() + Duration::from_secs(120);
    while build.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "go build timed out");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(build.0.wait().unwrap().success());
    true
}

fn encode_solid_png(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(width, height, image::Rgb(rgb));
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(img.as_raw(), width, height, image::ExtendedColorType::Rgb8)
        .unwrap();
    png
}

struct MockPrivate {
    dir: TempDir,
    stop: Arc<AtomicBool>,
    brightness: Arc<AtomicU8>,
    commands: Arc<Mutex<Vec<Vec<String>>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockPrivate {
    fn start(tag: &str, width: u32, height: u32, flip_on_click_x_gt: i32) -> Self {
        let dir = TempDir::new(tag);
        let sock = dir.0.join("control.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let brightness = Arc::new(AtomicU8::new(20));
        let brightness_bg = brightness.clone();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let commands_bg = commands.clone();

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut body = Vec::new();
                        let _ = stream.read_to_end(&mut body);
                        let args: Vec<String> = serde_json::from_slice(&body).unwrap();
                        commands_bg.lock().unwrap().push(args.clone());
                        let resp = match args.first().map(String::as_str) {
                            Some("info") => {
                                let mut out = b"+".to_vec();
                                out.extend_from_slice(
                                    json!({"backend":"sway","width":width,"height":height})
                                        .to_string()
                                        .as_bytes(),
                                );
                                out
                            }
                            Some("focus") => {
                                let mut out = b"+".to_vec();
                                out.extend_from_slice(
                                    json!({"id":77,"pid":4321,"app_id":"mock.editor","title":"Draft"})
                                        .to_string()
                                        .as_bytes(),
                                );
                                out
                            }
                            Some("frame") => {
                                let v = brightness_bg.load(Ordering::Acquire);
                                let png = encode_solid_png(width, height, [v, v, v]);
                                let mut out = Vec::with_capacity(1 + png.len());
                                out.push(b'+');
                                out.extend_from_slice(&png);
                                out
                            }
                            Some("click") => {
                                if let Some(x) = args.get(1).and_then(|s| s.parse::<i32>().ok()) {
                                    if x > flip_on_click_x_gt {
                                        brightness_bg.store(220, Ordering::Release);
                                    }
                                }
                                b"+OK\n".to_vec()
                            }
                            Some("move" | "drag" | "scroll" | "key" | "type") => b"+OK\n".to_vec(),
                            _ => b"-unsupported".to_vec(),
                        };
                        let _ = stream.write_all(&resp);
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            dir,
            stop,
            brightness,
            commands,
            handle: Some(handle),
        }
    }

    fn path(&self) -> &Path {
        &self.dir.0
    }
}

impl Drop for MockPrivate {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_http_request(socket: &TcpStream) -> (String, Value) {
    let timeout = Some(Duration::from_secs(5));
    socket.set_read_timeout(timeout).unwrap();
    socket.set_write_timeout(timeout).unwrap();
    let mut reader = BufReader::new(socket);
    let mut lines = reader.by_ref().lines().map(Result::unwrap);
    let request_line = lines.next().unwrap();
    let mut length = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        let (key, value) = line.split_once(':').unwrap();
        if key.eq_ignore_ascii_case("Content-Length") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let length = length.unwrap();
    assert!(length < 2 << 20);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    (request_line, json)
}

fn write_http_json(mut socket: TcpStream, body: &Value) {
    let reply = body.to_string();
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )
    .unwrap();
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
                thread::sleep(Duration::from_millis(10))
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
    if !build_planner(&dir.0.join("cua-planner")) {
        return;
    }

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

#[test]
fn private_desktop_cli_verbs_and_hardware_only_rejection() {
    let mock = MockPrivate::start("cli-priv", 320, 200, 999);
    let out_dir = TempDir::new("cli-priv-out");
    let run_cua = |args: &[&str]| -> Output {
        Command::new(env!("CARGO_BIN_EXE_cua"))
            .env_clear()
            .arg("--private")
            .arg(mock.path())
            .args(args)
            .output()
            .unwrap()
    };

    let status_out = run_cua(&["status"]);
    assert!(status_out.status.success(), "{status_out:?}");
    let status: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status["pointer_device"], "private-sway-pointer");
    assert_eq!(status["displays"][0]["name"], "SWAY-1");

    let displays_out = run_cua(&["displays"]);
    assert!(displays_out.status.success(), "{displays_out:?}");
    let displays: Value = serde_json::from_slice(&displays_out.stdout).unwrap();
    assert_eq!(displays[0]["name"], "SWAY-1");

    let focused_out = run_cua(&["focused"]);
    assert!(focused_out.status.success(), "{focused_out:?}");
    let focused = String::from_utf8(focused_out.stdout).unwrap();
    assert!(focused.contains("mock.editor") && focused.contains("Draft"));

    assert!(run_cua(&["click", "12", "34"]).status.success());
    assert!(run_cua(&["type", "héllo"]).status.success());
    assert!(run_cua(&["key", "ctrl+s"]).status.success());

    let shot_path = out_dir.0.join("shot.png");
    let shot = run_cua(&["screenshot", "-o", shot_path.to_str().unwrap(), "--max-side", "160"]);
    assert!(shot.status.success(), "{shot:?}");
    let img = image::open(&shot_path).unwrap();
    assert_eq!((img.width(), img.height()), (160, 100));

    // Hardware-only verbs must fail clearly under --private.
    for hw in [vec!["layout"], vec!["wake"], vec!["record", "status"]] {
        let out = run_cua(&hw);
        assert!(!out.status.success(), "{hw:?} should fail under --private");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("--private"), "{err}");
    }
}

#[test]
fn autonomous_execute_without_tty_records_unchanged_and_adapts() {
    let dir = TempDir::new("auto-exec");
    if !build_planner(&dir.0.join("cua-planner")) {
        return;
    }
    let mock = MockPrivate::start("auto-priv", 320, 200, 100);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );

    let stdout = dir.0.join("stdout");
    let stderr = dir.0.join("stderr");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cua"));
    cmd.env_clear()
        .arg("--private")
        .arg(mock.path())
        .args(["live", "--worker"])
        .arg(dir.0.join("cua-planner"))
        .args([
            "--endpoint",
            &endpoint,
            "--model",
            "local",
            "--execute",
            "--max-side",
            "320",
            "click the bright switch",
        ])
        .stdin(Stdio::null())
        .stdout(fs::File::create(&stdout).unwrap())
        .stderr(fs::File::create(&stderr).unwrap());
    let mut child = Process(cmd.spawn().unwrap());

    let mut step = 0;
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "autonomous cua live timed out");
        match listener.accept() {
            Ok((socket, _)) => {
                step += 1;
                let (line, req) = read_http_request(&socket);
                assert_eq!(line, "POST /v1/chat/completions HTTP/1.1");
                let text = req["messages"][1]["content"][0]["text"].as_str().unwrap();
                assert!(text.contains("Focused:"), "expected focus text in prompt: {text}");
                assert!(text.contains("mock.editor"), "expected Sway focus in prompt: {text}");
                let decision = match step {
                    1 => json!({"action":{"kind":"click","x":50,"y":50},"summary":"miss switch"}),
                    2 => {
                        assert!(
                            text.contains("submitted_screen_unchanged"),
                            "expected unchanged history entry: {text}"
                        );
                        json!({"action":{"kind":"click","x":150,"y":50},"summary":"hit switch"})
                    }
                    3 => {
                        assert!(
                            text.contains("submitted") && text.contains("hit switch"),
                            "expected submitted history entry: {text}"
                        );
                        json!({"done":true,"summary":"Switch toggled"})
                    }
                    _ => panic!("unexpected extra planner step {step}"),
                };
                write_http_json(
                    socket,
                    &json!({"choices":[{"message":{"content":decision.to_string()}}]}),
                );
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("accept failed: {e}"),
        }
    };
    let out_str = fs::read_to_string(&stdout).unwrap();
    let err_str = fs::read_to_string(&stderr).unwrap();
    assert!(status.success(), "stdout={out_str}\nstderr={err_str}");
    assert_eq!(step, 3);
    assert!(out_str.contains("Switch toggled"), "{out_str}");
    let cmds = mock.commands.lock().unwrap();
    assert!(cmds.iter().any(|c| c == &["click", "50", "50", "left", "1"]));
    assert!(cmds.iter().any(|c| c == &["click", "150", "50", "left", "1"]));
}

#[test]
fn decider_overrides_premature_done_and_cua_decide_works_end_to_end() {
    let dir = TempDir::new("decide-e2e");
    let planner_bin = dir.0.join("cua-planner");
    if !build_planner(&planner_bin) {
        return;
    }

    // Part 1: `cua providers --json` + `cua decide --no-image` with a custom providers.toml entry.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/v1/decisions", listener.local_addr().unwrap());

        let cfg_path = dir.0.join("providers.toml");
        fs::write(
            &cfg_path,
            format!(
                "[roles]\ndecider = \"myopenai/gpt-6-luna\"\n\n[providers.myopenai]\ndecision_api = \"openai\"\ndecision_endpoint = \"{endpoint}\"\napi_key_env = \"MY_CUSTOM_OPENAI_KEY\"\n\n[providers.secretlit]\napi = \"openai-compat\"\nbase_url = \"http://127.0.0.1:1/v1/chat/completions\"\napi_key = \"never-leak-this-token\"\n"
            ),
        )
        .unwrap();

        // Verify `cua providers --json` reports key status and never leaks secrets.
        let prov_out = Command::new(env!("CARGO_BIN_EXE_cua"))
            .env_clear()
            .env("MY_CUSTOM_OPENAI_KEY", "test-key-should-not-leak")
            .args(["providers", "--config"])
            .arg(&cfg_path)
            .arg("--json")
            .output()
            .unwrap();
        assert!(prov_out.status.success(), "{prov_out:?}");
        let prov_str = String::from_utf8(prov_out.stdout).unwrap();
        assert!(!prov_str.contains("test-key-should-not-leak"));
        assert!(!prov_str.contains("never-leak-this-token"));
        assert!(prov_str.contains("env:MY_CUSTOM_OPENAI_KEY (set)"));
        assert!(prov_str.contains("literal (set)"));

        let stdout = dir.0.join("decide-stdout");
        let stderr = dir.0.join("decide-stderr");
        let mut child = Process(
            Command::new(env!("CARGO_BIN_EXE_cua"))
                .env_clear()
                .env("MY_CUSTOM_OPENAI_KEY", "test-key")
                .args(["decide", "--config"])
                .arg(&cfg_path)
                .args(["--worker"])
                .arg(&planner_bin)
                .args([
                    "--no-image",
                    "--context",
                    "All 42 unit tests passed.",
                    "-q",
                    "passed=Did the tests pass?",
                    "-c",
                    "sev:low,high=What is the failure severity?",
                    "--json",
                ])
                .stdin(Stdio::null())
                .stdout(fs::File::create(&stdout).unwrap())
                .stderr(fs::File::create(&stderr).unwrap())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut served = false;
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "cua decide timed out");
            match listener.accept() {
                Ok((socket, _)) => {
                    let (line, req) = read_http_request(&socket);
                    assert_eq!(line, "POST /v1/decisions HTTP/1.1");
                    assert_eq!(req["model"], "gpt-6-luna");
                    assert_eq!(req["input"], "All 42 unit tests passed.");
                    write_http_json(
                        socket,
                        &json!({
                            "model": "gpt-6-luna",
                            "answers": [
                                {"type": "predicate", "name": "passed", "probability": 0.98},
                                {
                                    "type": "choice",
                                    "name": "sev",
                                    "choice": "low",
                                    "probabilities": [
                                        {"value": "low", "probability": 0.95},
                                        {"value": "high", "probability": 0.05}
                                    ],
                                    "confidence": 0.95
                                }
                            ]
                        }),
                    );
                    served = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("accept failed: {e}"),
            }
        };
        let out_str = fs::read_to_string(&stdout).unwrap();
        let err_str = fs::read_to_string(&stderr).unwrap();
        assert!(status.success() && served, "stdout={out_str}\nstderr={err_str}");
        let parsed: Value = serde_json::from_str(&out_str).unwrap();
        assert_eq!(parsed["answers"]["passed"]["probability"], 0.98);
        assert_eq!(parsed["answers"]["sev"]["choice"], "low");
    }

    // Part 2: `cua live --execute --decider gemini` overrides premature done once, then accepts verified done.
    {
        let mock = MockPrivate::start("verify-done", 320, 200, 100);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let plan_ep = format!("http://{addr}/v1/chat/completions");
        let dec_ep = format!("http://{addr}/v1beta/decisions");

        let stdout = dir.0.join("verify-stdout");
        let stderr = dir.0.join("verify-stderr");
        let mut child = Process(
            Command::new(env!("CARGO_BIN_EXE_cua"))
                .env_clear()
                .env("GOOGLE_AI_API_KEY", "test-gkey")
                .arg("--private")
                .arg(mock.path())
                .args(["live", "--worker"])
                .arg(&planner_bin)
                .args([
                    "--endpoint",
                    &plan_ep,
                    "--model",
                    "local",
                    "--decider",
                    "gemini",
                    "--decider-endpoint",
                    &dec_ep,
                    "--execute",
                    "--max-side",
                    "320",
                    "make screen bright",
                ])
                .stdin(Stdio::null())
                .stdout(fs::File::create(&stdout).unwrap())
                .stderr(fs::File::create(&stderr).unwrap())
                .spawn()
                .unwrap(),
        );

        let mut plan_calls = 0;
        let mut decide_calls = 0;
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "decider verify test timed out");
            match listener.accept() {
                Ok((socket, _)) => {
                    let (line, req) = read_http_request(&socket);
                    if line.starts_with("POST /v1/chat/completions") {
                        plan_calls += 1;
                        let text = req["messages"][1]["content"][0]["text"].as_str().unwrap();
                        let decision = match plan_calls {
                            1 => json!({"done":true,"summary":"Prematurely done"}),
                            2 => {
                                assert!(
                                    text.contains("done_rejected"),
                                    "expected verifier rejection in history: {text}"
                                );
                                json!({"action":{"kind":"click","x":150,"y":50},"summary":"brighten"})
                            }
                            3 => json!({"done":true,"summary":"Now actually bright"}),
                            _ => panic!("unexpected plan call {plan_calls}"),
                        };
                        write_http_json(
                            socket,
                            &json!({"choices":[{"message":{"content":decision.to_string()}}]}),
                        );
                    } else if line.starts_with("POST /v1beta/decisions") {
                        decide_calls += 1;
                        let prob = if decide_calls == 1 { 0.15 } else { 0.94 };
                        write_http_json(
                            socket,
                            &json!({
                                "answers": {
                                    "goal_completed": {
                                        "type": "noul",
                                        "noul": prob,
                                        "confidence": 0.95
                                    }
                                }
                            }),
                        );
                    } else {
                        panic!("unexpected HTTP request: {line}");
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("accept failed: {e}"),
            }
        };
        let out_str = fs::read_to_string(&stdout).unwrap();
        let err_str = fs::read_to_string(&stderr).unwrap();
        assert!(status.success(), "stdout={out_str}\nstderr={err_str}");
        assert_eq!(plan_calls, 3);
        assert_eq!(decide_calls, 2);
        assert!(out_str.contains("Now actually bright"), "{out_str}");
        assert_eq!(mock.brightness.load(Ordering::Acquire), 220);
    }
}
