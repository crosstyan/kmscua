use super::child::{format_stderr_ring, format_sticky_error, StderrRing, MAX_STDERR_TAIL_BYTES};
use super::paths::{
    build_controlled_path_with, resolve_helper_dir, validate_dir_components, validate_helper_dir,
};
use super::*;

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct TempDir0700(PathBuf);
impl TempDir0700 {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        for _ in 0..32 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = Path::new("/tmp").join(format!("cua-lazy-t-{prefix}-{}-{n}", std::process::id()));
            let mut b = std::fs::DirBuilder::new();
            b.mode(0o700);
            if b.create(&p).is_ok() {
                return Self(p);
            }
        }
        panic!("failed to create TempDir0700");
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir0700 {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn populate_helper_dir(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    for exe in ["start", "control"] {
        let p = dir.join(exe);
        std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn size_memory_and_posix_quoting_validation() {
    assert_eq!(parse_lazy_size(None).unwrap(), ("1280x720".into(), 1280, 720));
    assert_eq!(parse_lazy_size(Some("0160X0120")).unwrap(), ("160x120".into(), 160, 120));
    assert_eq!(parse_lazy_size(Some("4096x4096")).unwrap(), ("4096x4096".into(), 4096, 4096));
    for bad_size in ["", "1280", "159x720", "1280x119", "4097x720", "+640x480", "640 x 480"] {
        assert!(parse_lazy_size(Some(bad_size)).is_err(), "accepted {bad_size:?}");
    }

    assert_eq!(parse_memory_cap("512M", false).unwrap(), ("512M".into(), 512 << 20));
    assert_eq!(parse_memory_cap("1024G", false).unwrap(), ("1024G".into(), 1024 << 30));
    assert_eq!(parse_memory_cap("0", true).unwrap(), ("0".into(), 0));
    for bad_mem in ["", "0", "0M", "00", "0512M", "-4G", "512K", "1025G", "18446744073709551615G"] {
        assert!(parse_memory_cap(bad_mem, false).is_err(), "accepted {bad_mem:?}");
    }
    assert!(parse_memory_cap("0M", true).is_err());
    assert!(LazyPrivateConfig::from_cli(None, false, false, None, Some("0")).is_err());

    assert_eq!(posix_shell_quote("/usr/local/bin/control"), "'/usr/local/bin/control'");
    assert_eq!(posix_shell_quote("/tmp/dir with 'quote' $var"), "'/tmp/dir with '\\''quote'\\'' $var'");
}

#[test]
fn helper_discovery_enforces_lookup_order_ownership_and_decoupled_entrypoints() {
    let uid = std::fs::metadata("/proc/self").unwrap().uid();
    let root = TempDir0700::new("lookup");

    // 1. Installed `<prefix>/bin/cua` -> `<prefix>/lib/kmscua/private-desktop`
    let prefix = root.path().join("prefix");
    let bin_cua = prefix.join("bin/cua");
    std::fs::create_dir_all(bin_cua.parent().unwrap()).unwrap();
    std::fs::write(&bin_cua, b"").unwrap();
    let installed_lib = prefix.join("lib/kmscua/private-desktop");
    populate_helper_dir(&installed_lib);
    let found = resolve_helper_dir(None, &bin_cua, uid, &|| Ok(())).unwrap();
    assert_eq!(found.dir, installed_lib);

    // 2. Recognized `<repo>/target/{debug,release}/cua` -> `<repo>/private-desktop`
    let repo = root.path().join("repo");
    let target_cua = repo.join("target/debug/cua");
    std::fs::create_dir_all(target_cua.parent().unwrap()).unwrap();
    std::fs::write(&target_cua, b"").unwrap();
    populate_helper_dir(&repo.join("private-desktop"));
    let found_repo = resolve_helper_dir(None, &target_cua, uid, &|| Ok(())).unwrap();
    assert_eq!(found_repo.dir, repo.join("private-desktop"));

    // Unrecognized target triple path must fail without override.
    let custom_cua = repo.join("target/x86_64-unknown-linux-gnu/debug/cua");
    std::fs::create_dir_all(custom_cua.parent().unwrap()).unwrap();
    std::fs::write(&custom_cua, b"").unwrap();
    assert!(resolve_helper_dir(None, &custom_cua, uid, &|| Ok(())).is_err());

    // 3. Explicit override with spaces/quotes succeeds and never falls through on invalid path.
    let tricky_ov = root.path().join("my 'custom' helper dir");
    populate_helper_dir(&tricky_ov);
    let found_ov = resolve_helper_dir(Some(tricky_ov.as_os_str()), &custom_cua, uid, &|| Ok(())).unwrap();
    assert_eq!(found_ov.dir, tricky_ov);

    for bad in [OsStr::new(""), OsStr::new("relative/dir"), root.path().join("missing").as_os_str()] {
        assert!(resolve_helper_dir(Some(bad), &target_cua, uid, &|| Ok(())).is_err());
    }

    // World-writable `start` or symlinked `control` is rejected.
    std::fs::set_permissions(tricky_ov.join("start"), std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(validate_helper_dir(&tricky_ov, uid, &|| Ok(())).is_err());
    std::fs::set_permissions(tricky_ov.join("start"), std::fs::Permissions::from_mode(0o755)).unwrap();

    std::fs::remove_file(tricky_ov.join("control")).unwrap();
    std::os::unix::fs::symlink(tricky_ov.join("start"), tricky_ov.join("control")).unwrap();
    assert!(validate_helper_dir(&tricky_ov, uid, &|| Ok(())).is_err());
}

#[test]
fn controlled_path_and_python_reject_writable_dirs() {
    let uid = std::fs::metadata("/proc/self").unwrap().uid();
    let root = TempDir0700::new("path");
    let writable_dir = root.path().join("writable-bin");
    std::fs::create_dir_all(&writable_dir).unwrap();
    std::fs::set_permissions(&writable_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    let safe_dir = root.path().join("safe-bin");
    std::fs::create_dir_all(&safe_dir).unwrap();
    std::fs::set_permissions(&safe_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let raw = std::env::join_paths([Path::new("/tmp"), writable_dir.as_path(), safe_dir.as_path()]).unwrap();
    let controlled = build_controlled_path_with(uid, Some(&raw)).unwrap();
    let entries: Vec<&str> = controlled.split(':').collect();
    assert!(!entries.contains(&"/tmp"), "{controlled}");
    assert!(!entries.contains(&writable_dir.to_str().unwrap()), "{controlled}");
    let safe_idx = entries.iter().position(|e| *e == safe_dir.to_str().unwrap()).unwrap();
    assert!(safe_idx >= 1, "system dirs must precede user PATH: {controlled}");
    assert!(validate_dir_components(&writable_dir, uid, true, "python3 parent").is_err());
}

#[test]
fn sticky_error_formatting_keeps_single_tail_and_bounds_ring() {
    let merged = format_sticky_error(
        "private session replaced",
        None,
        Some("private desktop shutdown exited with exit status: 7"),
        " (SHORT_TAIL_ONCE)",
        false,
    );
    assert!(merged.contains("private session replaced") && merged.contains("exit status: 7"), "{merged}");
    assert_eq!(merged.matches("SHORT_TAIL_ONCE").count(), 1, "{merged}");

    let ring = Arc::new(Mutex::new(StderrRing { buf: VecDeque::new(), closed: true }));
    {
        let mut g = ring.lock().unwrap();
        for &b in "EARLY_FILLER_LINE\n".repeat(500).as_bytes().iter().chain(b"DISTINCT_END_MARKER\n") {
            if g.buf.len() >= MAX_STDERR_TAIL_BYTES {
                g.buf.pop_front();
            }
            g.buf.push_back(b);
        }
    }
    let tail = format_stderr_ring(&ring);
    assert!(tail.len() <= MAX_STDERR_TAIL_BYTES + 4);
    assert_eq!(tail.matches("DISTINCT_END_MARKER").count(), 1, "{tail}");
}

#[tokio::test]
async fn preflight_and_cleanup_overrun_errors_surface_cleanly() {
    let root = TempDir0700::new("cleanup-err");
    let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);

    // 1. Clean preflight failure (missing helpers) returns Ok(()) from finish_shutdown().
    let mut cfg_fast = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
    cfg_fast.libdir_override = Some(root.path().join("nonexistent-helpers").into_os_string());
    let backend_fast = LazyPrivateBackend::new(cfg_fast);
    assert_eq!(backend_fast.backend_info(), BackendInfo::SWAY_LAZY);
    let err =
        backend_fast.ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1))).await;
    assert!(err.is_err());
    let doc: Value = serde_json::from_str(&backend_fast.doctor(None)).unwrap();
    assert_eq!(doc["backend"], "sway:lazy");
    assert_eq!(doc["tier"], 1);
    assert_eq!(doc["private_lazy"], true);
    assert!(doc["daemon"].is_null());
    backend_fast.finish_shutdown().await.expect("clean preflight failure has no cleanup error");

    // 2. Bad READY JSON + helper holding past shutdown_budget -> sticky Failed + budget error on shutdown.
    let hang_helpers = root.path().join("hang-helpers");
    populate_helper_dir(&hang_helpers);
    std::fs::write(
        hang_helpers.join("start"),
        concat!(
            "#!/usr/bin/env python3\n",
            "import os, time\n",
            "os.write(1, b'not-json\\n')\n",
            "os.close(1)\n",
            "time.sleep(0.5)\n",
        ),
    )
    .unwrap();
    std::fs::set_permissions(hang_helpers.join("start"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg_hang = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
    cfg_hang.libdir_override = Some(hang_helpers.into_os_string());
    cfg_hang.launch_timeout = Duration::from_secs(3);
    cfg_hang.shutdown_budget = Duration::from_millis(120);
    let backend_hang = LazyPrivateBackend::new(cfg_hang);
    let err1 = backend_hang
        .ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1)))
        .await
        .err()
        .expect("bad READY JSON must fail");
    assert!(err1.message.contains("decode private desktop readiness JSON"), "{}", err1.message);

    let shut_err = backend_hang
        .finish_shutdown()
        .await
        .expect_err("finish_shutdown must surface cleanup budget overrun")
        .to_string();
    assert!(shut_err.contains("exceeded"), "{shut_err}");
}

#[tokio::test]
async fn stderr_collector_bounds_surviving_writer_and_invalid_utf8() {
    let root = TempDir0700::new("stderr-survive");
    let helpers = root.path().join("helpers");
    populate_helper_dir(&helpers);
    let stop_file = root.path().join("stop-writer");
    let started_file = root.path().join("writer-started");

    std::fs::write(
        helpers.join("start"),
        format!(
            concat!(
                "#!/usr/bin/env python3\n",
                "import os, pathlib, subprocess, sys, time\n",
                "buf = memoryview(b'A' * 40000 + b'\\xff\\xfePARENT_DIAG\\n')\n",
                "while buf:\n",
                "    buf = buf[os.write(2, buf):]\n",
                "code = (\n",
                "    'import os, pathlib, time\\n'\n",
                "    'end = time.monotonic() + 4.0\\n'\n",
                "    'stop_p = pathlib.Path({stop_f:?})\\n'\n",
                "    'ready_p = pathlib.Path({ready_f:?})\\n'\n",
                "    'chunk = (b\"CHILD_ACTIVE_DIAG\" + bytes([10])) * 256\\n'\n",
                "    'os.write(2, chunk)\\n'\n",
                "    'ready_p.write_text(\"1\")\\n'\n",
                "    'while time.monotonic() < end and not stop_p.exists():\\n'\n",
                "    '    try: os.write(2, chunk)\\n'\n",
                "    '    except OSError: break\\n'\n",
                ")\n",
                "subprocess.Popen([sys.executable, '-c', code], ",
                "stdin=subprocess.DEVNULL, stdout=2, stderr=2, start_new_session=True)\n",
                "w_end = time.monotonic() + 2.0\n",
                "while not pathlib.Path({ready_f:?}).is_file() and time.monotonic() < w_end:\n",
                "    time.sleep(0.005)\n",
                "os.close(1)\n",
                "sys.exit(1)\n",
            ),
            stop_f = stop_file.display().to_string(),
            ready_f = started_file.display().to_string(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(helpers.join("start"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
    cfg.libdir_override = Some(helpers.into_os_string());
    cfg.launch_timeout = Duration::from_secs(3);
    let backend = LazyPrivateBackend::new(cfg);
    let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);

    let t0 = Instant::now();
    let res = tokio::time::timeout(
        Duration::from_secs(2),
        backend.ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1))),
    )
    .await
    .expect("ensure_started hung on surviving stderr writer");
    assert!(res.is_err());
    assert!(t0.elapsed() < Duration::from_millis(900), "took {:?}", t0.elapsed());

    let doc = backend.current_failed_doctor(None);
    assert!(doc.contains("CHILD_ACTIVE_DIAG"), "{doc}");
    let dj: Value = serde_json::from_str(&doc).unwrap();
    assert!(dj["daemon_error"].as_str().unwrap().len() <= MAX_STDERR_TAIL_BYTES + 1024);
    backend.finish_shutdown().await.expect("prompt pre-READY exit 1 has no cleanup error");
    let _ = std::fs::write(&stop_file, "stop");
}

#[tokio::test]
async fn cancellation_after_protocol_error_or_nonzero_cleanup_stays_sticky_failed() {
    let root = TempDir0700::new("b4-race");
    let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);

    // Case A: Malformed READY followed by cancel during cleanup exit 3 -> sticky Failed, 1 spawn.
    let helpers = root.path().join("helpers-proto");
    populate_helper_dir(&helpers);
    let entered = root.path().join("entered");
    let release = root.path().join("release");
    let spawns = root.path().join("spawns");
    std::fs::write(
        helpers.join("start"),
        format!(
            concat!(
                "#!/usr/bin/env python3\n",
                "import os, pathlib, sys, time\n",
                "open({spawns:?}, 'a').write('1\\n')\n",
                "os.write(1, b'malformed-ready\\n')\n",
                "os.close(1)\n",
                "sys.stdin.read()\n",
                "open({ent:?}, 'w').write('1')\n",
                "end = time.monotonic() + 2.0\n",
                "while not pathlib.Path({rel:?}).exists() and time.monotonic() < end:\n",
                "    time.sleep(0.01)\n",
                "sys.exit(3)\n",
            ),
            spawns = spawns.display().to_string(),
            ent = entered.display().to_string(),
            rel = release.display().to_string(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(helpers.join("start"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
    cfg.libdir_override = Some(helpers.into_os_string());
    let backend = Arc::new(LazyPrivateBackend::new(cfg));
    let cf = Arc::new(AtomicBool::new(false));
    let n = Arc::new(tokio::sync::Notify::new());
    let (b_c, cf_c, n_c, srx_c) = (backend.clone(), cf.clone(), n.clone(), shut_rx.clone());
    let t = tokio::spawn(async move {
        b_c.ensure_started(
            "ping",
            move || cf_c.load(Ordering::Acquire),
            async move { n_c.notified().await },
            &srx_c,
            |_| Ok((1, 1)),
        )
        .await
    });
    let dl = Instant::now() + Duration::from_secs(2);
    while !entered.is_file() {
        assert!(Instant::now() < dl);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cf.store(true, Ordering::Release);
    n.notify_waiters();
    std::fs::write(&release, "1").unwrap();
    let _ = t.await.unwrap();

    let retry = backend
        .ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1)))
        .await
        .err()
        .expect("retry after protocol error must stay sticky Failed");
    assert!(retry.message.contains("decode private desktop readiness JSON"), "{}", retry.message);
    assert_eq!(std::fs::read_to_string(&spawns).unwrap().lines().count(), 1);
    let shut_err = backend.finish_shutdown().await.expect_err("exit 3 cleanup must surface").to_string();
    assert!(shut_err.contains("3"), "{shut_err}");

    // Case B: Pure pre-READY cancel whose cleanup exits 3 -> sticky Failed + error on shutdown.
    let helpers2 = root.path().join("helpers-cancel");
    populate_helper_dir(&helpers2);
    let waiting = root.path().join("waiting");
    std::fs::write(
        helpers2.join("start"),
        format!(
            "#!/usr/bin/env python3\nimport sys\nopen({:?}, 'w').write('1')\nsys.stdin.read()\nsys.exit(3)\n",
            waiting.display().to_string()
        ),
    )
    .unwrap();
    std::fs::set_permissions(helpers2.join("start"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg2 = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
    cfg2.libdir_override = Some(helpers2.into_os_string());
    let backend2 = Arc::new(LazyPrivateBackend::new(cfg2));
    let cf2 = Arc::new(AtomicBool::new(false));
    let n2 = Arc::new(tokio::sync::Notify::new());
    let (b2, cf2_c, n2_c, srx2) = (backend2.clone(), cf2.clone(), n2.clone(), shut_rx.clone());
    let t2 = tokio::spawn(async move {
        b2.ensure_started(
            "ping",
            move || cf2_c.load(Ordering::Acquire),
            async move { n2_c.notified().await },
            &srx2,
            |_| Ok((1, 1)),
        )
        .await
    });
    let dl2 = Instant::now() + Duration::from_secs(2);
    while !waiting.is_file() {
        assert!(Instant::now() < dl2);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cf2.store(true, Ordering::Release);
    n2.notify_waiters();
    let _ = t2.await.unwrap();

    let retry2 =
        backend2.ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1))).await;
    assert!(retry2.is_err(), "non-zero cleanup exit on cancel must become sticky Failed");
    assert!(backend2.finish_shutdown().await.is_err());
}

#[tokio::test]
async fn clean_cancel_during_connect_restores_idle_and_post_commit_crash_is_sticky() {
    let root = TempDir0700::new("lifecycle");
    let helpers = root.path().join("helpers");
    populate_helper_dir(&helpers);
    let state_dir = root.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let mode_file = state_dir.join("mode");
    std::fs::write(&mode_file, "full_backlog").unwrap();

    std::fs::write(
        helpers.join("start"),
        format!(
            concat!(
                "#!/usr/bin/env python3\n",
                "import json, os, pathlib, select, socket, shutil, sys\n",
                "ST = pathlib.Path({st:?})\n",
                "mode = (ST / 'mode').read_text().strip()\n",
                "sdir = ST / f's-{{os.getpid()}}'\n",
                "os.mkdir(sdir, 0o700)\n",
                "cs = socket.socket(socket.AF_UNIX)\n",
                "cs.bind(str(sdir / 'control.sock'))\n",
                "os.chmod(sdir / 'control.sock', 0o600)\n",
                "if mode == 'full_backlog':\n",
                "    cs.listen(1)\n",
                "    fillers = []\n",
                "    for _ in range(8):\n",
                "        f = socket.socket(socket.AF_UNIX)\n",
                "        f.setblocking(False)\n",
                "        try: f.connect(str(sdir / 'control.sock')); fillers.append(f)\n",
                "        except BlockingIOError: f.close(); break\n",
                "else:\n",
                "    cs.listen(4)\n",
                "sd_st, cs_st = os.lstat(sdir), os.lstat(sdir / 'control.sock')\n",
                "rec = json.dumps({{'v':1,'dir':str(sdir),'dir_dev':sd_st.st_dev,'dir_ino':sd_st.st_ino,",
                "'control_dev':cs_st.st_dev,'control_ino':cs_st.st_ino,'width':640,'height':480,",
                "'tablet':False,'xwayland':False}}, separators=(',',':')).encode() + b'\\n'\n",
                "os.write(1, rec); os.close(1)\n",
                "if mode == 'full_backlog':\n",
                "    (ST / 'backlog_ready').write_text('1')\n",
                "    sys.stdin.read()\n",
                "    cs.close(); shutil.rmtree(sdir, ignore_errors=True); sys.exit(0)\n",
                "cs.setblocking(False)\n",
                "while not (ST / 'crash_now').exists():\n",
                "    r, _, _ = select.select([cs, 0], [], [], 0.02)\n",
                "    if 0 in r and not os.read(0, 64): break\n",
                "    if cs in r:\n",
                "        c, _ = cs.accept()\n",
                "        if json.loads(c.recv(1024).decode()) == ['info']:\n",
                "            c.sendall(b'+{{\"backend\":\"sway\",\"width\":640,\"height\":480}}\\n')\n",
                "        c.close()\n",
                "if (ST / 'crash_now').exists():\n",
                "    sys.stderr.write('TERMINAL_CRASH_TAIL\\n'); sys.stderr.flush(); sys.exit(7)\n",
                "cs.close(); shutil.rmtree(sdir, ignore_errors=True)\n",
            ),
            st = state_dir.display().to_string(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(helpers.join("start"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
    cfg.libdir_override = Some(helpers.into_os_string());
    let backend = Arc::new(LazyPrivateBackend::new(cfg));
    let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);

    // 1. Cancel during connect EAGAIN retry -> restores Idle cleanly!
    let cf = Arc::new(AtomicBool::new(false));
    let n = Arc::new(tokio::sync::Notify::new());
    let (b1, cf1, n1, srx1) = (backend.clone(), cf.clone(), n.clone(), shut_rx.clone());
    let t1 = tokio::spawn(async move {
        b1.ensure_started(
            "ping",
            move || cf1.load(Ordering::Acquire),
            async move { n1.notified().await },
            &srx1,
            |_| Ok((1, 1)),
        )
        .await
    });
    let dl = Instant::now() + Duration::from_secs(2);
    while !state_dir.join("backlog_ready").is_file() {
        assert!(Instant::now() < dl);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    cf.store(true, Ordering::Release);
    n.notify_waiters();
    assert_eq!(t1.await.unwrap().err().unwrap().message, "request cancelled");

    // 2. Subsequent start in normal mode succeeds and commits!
    std::fs::write(&mode_file, "normal").unwrap();
    let pin = Arc::new(Mutex::new(None));
    let pin_c = pin.clone();
    let adm = backend
        .ensure_started(
            "ping",
            || false,
            std::future::pending(),
            &shut_rx,
            move |d| {
                let id = d.socket_pin_id();
                *pin_c.lock().unwrap() = Some(id);
                Ok(id)
            },
        )
        .await
        .expect("clean cancel should have restored Idle");
    assert!(matches!(adm, LazyAdmission::Ready));
    let pin_id = pin.lock().unwrap().unwrap();
    assert!(backend.is_committed_pin_still_live_fast(pin_id));

    // 3. Post-commit crash (exit 7) flips alive_flag immediately, captures stderr tail, stays Failed.
    std::fs::write(state_dir.join("crash_now"), "1").unwrap();
    let dl2 = Instant::now() + Duration::from_secs(2);
    let doc = loop {
        let d = backend.current_failed_doctor(None);
        if d.contains("TERMINAL_CRASH_TAIL") {
            break d;
        }
        assert!(Instant::now() < dl2, "stderr tail missing: {d}");
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    assert!(!backend.is_committed_pin_still_live_fast(pin_id));
    assert!(matches!(backend.observe_committed_pin(pin_id), CommittedPinObservation::Exited(_)));
    assert!(doc.contains("7") && doc.contains("TERMINAL_CRASH_TAIL"), "{doc}");
    backend.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_between_readiness_and_commit_surfaces_cleanup_error_while_clean_cancel_retries() {
    let root = TempDir0700::new("s2-race");
    let helpers = root.path().join("helpers");
    populate_helper_dir(&helpers);
    let state_dir = root.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();

    std::fs::write(
        helpers.join("start"),
        format!(
            concat!(
                "#!/usr/bin/env python3\n",
                "import json, os, pathlib, select, socket, shutil, sys\n",
                "ST = pathlib.Path({st:?})\n",
                "rc = int((ST / 'exit_code').read_text().strip())\n",
                "pause_info = (ST / 'pause_info').exists()\n",
                "sdir = ST / f's-{{os.getpid()}}'\n",
                "os.mkdir(sdir, 0o700)\n",
                "cs = socket.socket(socket.AF_UNIX)\n",
                "cs.bind(str(sdir / 'control.sock'))\n",
                "os.chmod(sdir / 'control.sock', 0o600)\n",
                "cs.listen(4)\n",
                "sd_st, cs_st = os.lstat(sdir), os.lstat(sdir / 'control.sock')\n",
                "rec = json.dumps({{'v':1,'dir':str(sdir),'dir_dev':sd_st.st_dev,'dir_ino':sd_st.st_ino,",
                "'control_dev':cs_st.st_dev,'control_ino':cs_st.st_ino,'width':640,'height':480,",
                "'tablet':False,'xwayland':False}}, separators=(',',':')).encode() + b'\\n'\n",
                "os.write(1, rec); os.close(1)\n",
                "cs.setblocking(False)\n",
                "while True:\n",
                "    r, _, _ = select.select([cs, 0], [], [], 0.02)\n",
                "    if 0 in r and not os.read(0, 64):\n",
                "        break\n",
                "    if cs in r:\n",
                "        c, _ = cs.accept()\n",
                "        data = c.recv(1024)\n",
                "        if pause_info:\n",
                "            (ST / 'info_seen').write_text('1')\n",
                "            sys.stdin.read()\n",
                "            c.close(); break\n",
                "        if data and json.loads(data.decode()) == ['info']:\n",
                "            c.sendall(b'+{{\"backend\":\"sway\",\"width\":640,\"height\":480}}\\n')\n",
                "        c.close()\n",
                "cs.close(); shutil.rmtree(sdir, ignore_errors=True)\n",
                "sys.exit(rc)\n",
            ),
            st = state_dir.display().to_string(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(helpers.join("start"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let make_backend = || {
        let mut cfg = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
        cfg.libdir_override = Some(helpers.clone().into_os_string());
        Arc::new(LazyPrivateBackend::new(cfg))
    };

    // 1. Shutdown flips Idle -> Closed between worker readiness and commit (`teardown_launched`
    //    path): helper exits 3 on lifetime EOF and `finish_shutdown()` MUST surface exit 3.
    {
        std::fs::write(state_dir.join("exit_code"), "3").unwrap();
        let backend = make_backend();
        let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);
        let b_cb = backend.clone();
        let err = backend
            .ensure_started(
                "ping",
                || false,
                std::future::pending(),
                &shut_rx,
                move |_| {
                    b_cb.begin_shutdown();
                    anyhow::bail!("commit raced shutdown")
                },
            )
            .await
            .err()
            .expect("shutdown during commit must fail ensure_started");
        assert!(err.message.contains("commit raced shutdown"), "{}", err.message);

        let shut_err = backend
            .finish_shutdown()
            .await
            .expect_err("finish_shutdown must preserve cleanup exit 3 after Closed transition")
            .to_string();
        assert!(shut_err.contains("3"), "{shut_err}");
    }

    // 2. Shutdown arrives right inside commit_endpoint returning Ok (post-`spawn_monitor`
    //    closing transition): monitor tears down helper exiting 3 and `finish_shutdown()` surfaces it.
    {
        std::fs::write(state_dir.join("exit_code"), "3").unwrap();
        let backend = make_backend();
        let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);
        let b_cb = backend.clone();
        let err = backend
            .ensure_started(
                "ping",
                || false,
                std::future::pending(),
                &shut_rx,
                move |d| {
                    b_cb.begin_shutdown();
                    Ok(d.socket_pin_id())
                },
            )
            .await
            .err()
            .expect("shutdown before Running commit must reject launch");
        assert!(err.message.contains("shutting down"), "{}", err.message);

        let shut_err = backend
            .finish_shutdown()
            .await
            .expect_err("finish_shutdown must surface exit 3 from monitor shutdown")
            .to_string();
        assert!(shut_err.contains("3"), "{shut_err}");
    }

    // 3. Clean cancellation (connection stays open, helper exits 0 on EOF) restores Idle and
    //    allows a subsequent launch on the same backend to commit cleanly.
    {
        std::fs::write(state_dir.join("exit_code"), "0").unwrap();
        std::fs::write(state_dir.join("pause_info"), "1").unwrap();
        let backend = make_backend();
        let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);
        let cf = Arc::new(AtomicBool::new(false));
        let n = Arc::new(tokio::sync::Notify::new());
        let (b1, cf1, n1, srx1) = (backend.clone(), cf.clone(), n.clone(), shut_rx.clone());
        let t1 = tokio::spawn(async move {
            b1.ensure_started(
                "ping",
                move || cf1.load(Ordering::Acquire),
                async move { n1.notified().await },
                &srx1,
                |d| Ok(d.socket_pin_id()),
            )
            .await
        });
        let dl = Instant::now() + Duration::from_secs(2);
        while !state_dir.join("info_seen").is_file() {
            assert!(Instant::now() < dl, "helper did not receive info before cancel");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cf.store(true, Ordering::Release);
        n.notify_waiters();
        assert_eq!(t1.await.unwrap().err().unwrap().message, "request cancelled");

        let _ = std::fs::remove_file(state_dir.join("pause_info"));
        let _ = std::fs::remove_file(state_dir.join("info_seen"));
        let adm = backend
            .ensure_started("ping", || false, std::future::pending(), &shut_rx, |d| Ok(d.socket_pin_id()))
            .await
            .expect("clean cancellation must restore Idle and permit retry");
        assert!(matches!(adm, LazyAdmission::Ready));
        backend.finish_shutdown().await.expect("clean shutdown should succeed");
    }
}
