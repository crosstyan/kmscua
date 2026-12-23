use image::{codecs::png::PngEncoder, ImageEncoder};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    os::unix::{
        fs::DirBuilderExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    process::{Command, Output},
    thread,
};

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
    handle: Option<thread::JoinHandle<()>>,
}

impl MockPrivate {
    fn start(width: u32, height: u32) -> Self {
        let dir = TempDir::new("cli-priv");
        let listener = UnixListener::bind(dir.0.join("control.sock")).unwrap();
        let handle = thread::spawn(move || {
            let png = encode_solid_png(width, height, [20; 3]);
            let info = json!({"backend":"sway","width":width,"height":height}).to_string();
            let focus =
                json!({"id":77,"pid":4321,"app_id":"mock.editor","title":"Draft"}).to_string();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut body = Vec::new();
                stream.read_to_end(&mut body).unwrap();
                if body.is_empty() {
                    break;
                }
                let args: Vec<String> = serde_json::from_slice(&body).unwrap();
                let response: &[u8] = match args[0].as_str() {
                    "info" => info.as_bytes(),
                    "focus" => focus.as_bytes(),
                    "frame" => &png,
                    "click" | "type" | "key" => b"OK\n",
                    _ => panic!("unexpected command {args:?}"),
                };
                stream.write_all(b"+").unwrap();
                stream.write_all(response).unwrap();
            }
        });
        Self {
            dir,
            handle: Some(handle),
        }
    }
}

impl Drop for MockPrivate {
    fn drop(&mut self) {
        drop(UnixStream::connect(self.dir.0.join("control.sock")));
        let result = self.handle.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap()
        }
    }
}

#[test]
fn private_desktop_cli_verbs_and_hardware_only_rejection() {
    let mock = MockPrivate::start(320, 200);
    let out_dir = TempDir::new("cli-priv-out");
    let run_cua = |args: &[&str]| -> Output {
        Command::new(env!("CARGO_BIN_EXE_cua"))
            .env_clear()
            .arg("--private")
            .arg(&mock.dir.0)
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
    let shot = run_cua(&[
        "screenshot",
        "-o",
        shot_path.to_str().unwrap(),
        "--max-side",
        "160",
    ]);
    assert!(shot.status.success(), "{shot:?}");
    let img = image::open(&shot_path).unwrap();
    assert_eq!((img.width(), img.height()), (160, 100));

    for hw in [vec!["layout"], vec!["wake"], vec!["record", "status"]] {
        let out = run_cua(&hw);
        assert!(!out.status.success(), "{hw:?} should fail under --private");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("--private"), "{err}");
    }
}
