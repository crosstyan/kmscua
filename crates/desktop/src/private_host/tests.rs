use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::PollFlags;
use rustix::net::{listen, socketpair, AddressFamily, SocketFlags, SocketType};
use serde_json::{json, Value};

use super::paths::{
    allocate_lazy_session_dir, allocate_runtime_and_home, allocate_runtime_and_home_with_xdg,
    bind_pinned_socket, build_controlled_path, check_unix_path, current_uid, open_pinned_socket,
    open_session_dir, resolve_tablet_so, set_cloexec, usable_xdg_runtime_base_from, validate_local_deps_usr,
    validate_tablet_so, VerifiedExe, MAX_UNIX_PATH, MAX_XDG_RUNTIME_BASE,
};
use super::procs::{
    classify_zombie_thread_group, mark_inherited_fds_cloexec, match_session_orphan, parse_stat,
    stop_managed_groups, stream_environ_has_markers, sweep_session_orphans, EofMonitor, GroupState,
    ManagedGroup, PidfdBackend, RegisteredRuns, StopControl, SysEnv, ZombieClass,
};
use super::scope::{
    build_ready_line, cleanup_borrowed_if_outer_dead, cleanup_verified_scope, connect_pinned_seqpacket_relay,
    join_verified_scope, receive_relay_handles, scope_is_empty, validate_inner_ready_line,
    verify_scope_limits, BorrowedDirs,
};
use super::server::FsCleanupTracker;
use super::sway::{
    build_guest_env, count_sway_windows, has_file_capabilities_with, parse_chord, parse_memory_limit,
    parse_size, read_elf64_pt_interp, sway_launch_argv_with, validate_app_env, which_in_path, EnvMap,
};
use super::tablet::parse_stroke;

fn make_temp_0755(prefix: &str) -> tempfile::TempDir {
    let td = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
    fs::set_permissions(td.path(), fs::Permissions::from_mode(0o755)).unwrap();
    td
}

fn fake_elf64(interp: &[u8]) -> Vec<u8> {
    let phoff: u64 = 64;
    let phent: u16 = 56;
    let phnum: u16 = 1;
    let poff: u64 = 128;
    let mut ehdr = vec![0u8; 64];
    ehdr[0..6].copy_from_slice(b"\x7fELF\x02\x01");
    ehdr[32..40].copy_from_slice(&phoff.to_le_bytes());
    ehdr[54..56].copy_from_slice(&phent.to_le_bytes());
    ehdr[56..58].copy_from_slice(&phnum.to_le_bytes());
    let mut ph = vec![0u8; phent as usize];
    ph[0..4].copy_from_slice(&3u32.to_le_bytes());
    ph[4..8].copy_from_slice(&4u32.to_le_bytes());
    ph[8..16].copy_from_slice(&poff.to_le_bytes());
    ph[32..40].copy_from_slice(&(interp.len() as u64).to_le_bytes());
    let mut out = Vec::new();
    out.extend_from_slice(&ehdr);
    out.extend_from_slice(&ph);
    out.resize(poff as usize, 0);
    out.extend_from_slice(interp);
    out
}

fn fake_stat(pid: i32, state: char, pgrp: i32, sid: i32, start: u64) -> Vec<u8> {
    let zeros = vec!["0"; 15].join(" ");
    format!("{pid} (proc name) {state} 1 {pgrp} {sid} {zeros} {start}\n").into_bytes()
}

fn make_pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [0i32; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    assert_eq!(rc, 0);
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

#[test]
fn xdg_runtime_base_53_vs_54_byte_fallback_and_utf8_unix_path_boundary() {
    assert_eq!(MAX_XDG_RUNTIME_BASE, 53);
    let td = make_temp_0755("pd-xdg-");
    let base_len = td.path().as_os_str().as_bytes().len();
    let pad53 = 53 - base_len - 1;
    let pad54 = 54 - base_len - 1;
    assert!(pad53 > 0);
    let d53 = td.path().join("x".repeat(pad53));
    let d54 = td.path().join("y".repeat(pad54));
    fs::create_dir(&d53).unwrap();
    fs::create_dir(&d54).unwrap();
    fs::set_permissions(&d53, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&d54, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(d53.as_os_str().as_bytes().len(), 53);
    assert_eq!(d54.as_os_str().as_bytes().len(), 54);

    assert_eq!(usable_xdg_runtime_base_from(Some(d53.as_os_str())), Some(d53.clone()));
    let (mut rt53, mut home53) = allocate_runtime_and_home_with_xdg(Some(d53.as_os_str())).unwrap();
    assert_eq!(rt53.path.parent(), Some(d53.as_path()));
    assert_eq!(home53.path.parent(), Some(Path::new("/tmp")));
    assert!(rt53.remove_tree_if_same().unwrap());
    assert!(home53.remove_tree_if_same().unwrap());

    assert_eq!(usable_xdg_runtime_base_from(Some(d54.as_os_str())), None);
    let (mut rt54, mut home54) = allocate_runtime_and_home_with_xdg(Some(d54.as_os_str())).unwrap();
    assert_eq!(rt54.path.parent(), Some(Path::new("/tmp")));
    assert!(rt54.remove_tree_if_same().unwrap());
    assert!(home54.remove_tree_if_same().unwrap());

    // 107 ASCII bytes passes; 108 fails.
    let p107 = PathBuf::from(format!("/{}", "a".repeat(MAX_UNIX_PATH - 1)));
    assert_eq!(check_unix_path(&p107).unwrap().len(), MAX_UNIX_PATH);
    let p108 = PathBuf::from(format!("/{}", "a".repeat(MAX_UNIX_PATH)));
    assert!(check_unix_path(&p108).is_err());

    // Multibyte UTF-8: '好' is 3 encoded bytes; 35*3 + 2 = 107 passes, 36*3 = 108 fails.
    let u107 = PathBuf::from(format!("/a{}", "好".repeat(35)));
    assert_eq!(check_unix_path(&u107).unwrap().len(), 107);
    let u108 = PathBuf::from(format!("/{}", "好".repeat(36)));
    assert!(check_unix_path(&u108).is_err());
}

#[test]
fn owned_dir_lock_replacement_and_pinned_socket_invariants() {
    let td = make_temp_0755("pd-pin-");
    let sdir = td.path().join("sess");
    let mut od = open_session_dir(&sdir, true, true, true).unwrap();
    assert!(od.created && od.locked && od.matches_path().unwrap());
    assert!(open_session_dir(&sdir, true, true, true).is_err());

    let (sock, mut pin) = bind_pinned_socket(&od, "control.sock", SocketType::STREAM).unwrap();
    assert!(pin.matches());
    // Refuses existing bind target.
    assert!(bind_pinned_socket(&od, "control.sock", SocketType::STREAM).is_err());

    // Replacing socket detects mismatch and preserves replacement on unlink_if_same.
    fs::remove_file(sdir.join("control.sock")).unwrap();
    let _replacement = UnixListener::bind(sdir.join("control.sock")).unwrap();
    assert!(!pin.matches());
    assert!(!pin.unlink_if_same().unwrap());
    assert!(sdir.join("control.sock").exists());
    drop(sock);
    od.close();

    // Lazy session dir & runtime/home allocation and cleanup.
    let mut lazy = allocate_lazy_session_dir().unwrap();
    let (mut rt, mut home) = allocate_runtime_and_home().unwrap();
    let (lp, rp, hp) = (lazy.path.clone(), rt.path.clone(), home.path.clone());
    assert!(lazy.remove_empty_if_created().unwrap());
    assert!(rt.remove_tree_if_same().unwrap());
    assert!(home.remove_tree_if_same().unwrap());
    assert!(!lp.exists() && !rp.exists() && !hp.exists());
}

#[test]
fn deps_tablet_so_and_controlled_path_validation() {
    let td = make_temp_0755("pd-deps-");
    let uid = current_uid();

    let h = td.path().join("hroot");
    let deps = h.join(".deps");
    let usr = deps.join("usr");
    fs::create_dir_all(usr.join("bin")).unwrap();
    fs::create_dir_all(usr.join("lib")).unwrap();
    fs::set_permissions(&h, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&deps, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&usr, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(usr.join("bin"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(usr.join("lib"), fs::Permissions::from_mode(0o755)).unwrap();
    let tool = usr.join("bin/tool");
    fs::write(&tool, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();

    let tso = deps.join("tablet.so");
    fs::write(&tso, b"\x7fELF").unwrap();
    fs::set_permissions(&tso, fs::Permissions::from_mode(0o644)).unwrap();

    assert_eq!(validate_local_deps_usr(Some(&usr), uid).unwrap(), Some(fs::canonicalize(&usr).unwrap()));
    assert_eq!(validate_tablet_so(&tso, uid).unwrap(), tso);

    // Writable helper root refused.
    fs::set_permissions(&h, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(validate_local_deps_usr(Some(&usr), uid).is_err());
    assert!(validate_tablet_so(&tso, uid).is_err());
    fs::set_permissions(&h, fs::Permissions::from_mode(0o755)).unwrap();

    // Writable file inside .deps/usr/bin refused.
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(validate_local_deps_usr(Some(&usr), uid).is_err());
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();

    // Symlink cycle inside .deps/usr/lib does not hang.
    std::os::unix::fs::symlink(usr.join("lib"), usr.join("lib/loop")).unwrap();
    assert_eq!(validate_local_deps_usr(Some(&usr), uid).unwrap(), Some(fs::canonicalize(&usr).unwrap()));
    fs::remove_file(usr.join("lib/loop")).unwrap();

    // Symlinked tablet.so refused.
    let real_so = deps.join("real.so");
    fs::rename(&tso, &real_so).unwrap();
    std::os::unix::fs::symlink(&real_so, &tso).unwrap();
    assert!(validate_tablet_so(&tso, uid).is_err());

    // Delimiter ':' in canonical .deps/usr target refused.
    let bad_target = td.path().join("bad:dir");
    fs::create_dir(&bad_target).unwrap();
    fs::set_permissions(&bad_target, fs::Permissions::from_mode(0o755)).unwrap();
    let h2 = td.path().join("h2");
    fs::create_dir_all(h2.join(".deps")).unwrap();
    fs::set_permissions(&h2, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(h2.join(".deps"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&bad_target, h2.join(".deps/usr")).unwrap();
    assert!(validate_local_deps_usr(Some(&h2.join(".deps/usr")), uid).is_err());

    // Prefix & checkout tablet.so resolution + bad override fails closed.
    let pfx = td.path().join("pfx");
    fs::create_dir_all(pfx.join("bin")).unwrap();
    fs::create_dir_all(pfx.join("lib/kmscua")).unwrap();
    fs::set_permissions(&pfx, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(pfx.join("lib"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(pfx.join("lib/kmscua"), fs::Permissions::from_mode(0o755)).unwrap();
    let pfx_tso = pfx.join("lib/kmscua/tablet.so");
    fs::write(&pfx_tso, b"\x7fELF").unwrap();
    fs::set_permissions(&pfx_tso, fs::Permissions::from_mode(0o644)).unwrap();
    let fake_exe = VerifiedExe {
        canonical_path: pfx.join("bin/cua"),
        canonical_str: pfx.join("bin/cua").to_str().unwrap().to_owned(),
        dev: 1,
        ino: 2,
    };
    assert_eq!(resolve_tablet_so(&fake_exe, None, uid).unwrap(), pfx_tso);
    assert!(resolve_tablet_so(&fake_exe, Some(OsStr::new("relative/tablet.so")), uid).is_err());
    assert!(resolve_tablet_so(&fake_exe, Some(OsStr::new("/nonexistent/tablet.so")), uid).is_err());
    assert_eq!(resolve_tablet_so(&fake_exe, Some(real_so.as_os_str()), uid).unwrap(), real_so);

    // Controlled PATH skips /tmp and writable dirs.
    let wdir = td.path().join("wbin");
    let sdir = td.path().join("sbin");
    fs::create_dir(&wdir).unwrap();
    fs::create_dir(&sdir).unwrap();
    fs::set_permissions(&wdir, fs::Permissions::from_mode(0o777)).unwrap();
    fs::set_permissions(&sdir, fs::Permissions::from_mode(0o755)).unwrap();
    let raw = std::env::join_paths([Path::new("/tmp"), &wdir, &sdir]).unwrap();
    let controlled = build_controlled_path(uid, Some(&raw)).unwrap();
    let entries: Vec<&str> = controlled.split(':').collect();
    assert!(!entries.contains(&"/tmp"));
    assert!(!entries.contains(&wdir.to_str().unwrap()));
    assert!(entries.contains(&sdir.to_str().unwrap()));

    // VerifiedExe succeeds on current test binary.
    assert!(VerifiedExe::verify_current().is_ok());
}

#[test]
fn app_env_v1_guest_env_elf64_xattr_and_sway_parsers() {
    let td = make_temp_0755("pd-sway-");
    let uid = current_uid();
    let rt = td.path().join("rt");
    let home = td.path().join("home");
    fs::create_dir(&rt).unwrap();
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&rt, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let _s1 = UnixListener::bind(rt.join("wayland-1")).unwrap();
    let _s2 = UnixListener::bind(rt.join("sway-ipc.sock")).unwrap();
    let _s3 = UnixListener::bind(rt.join("bus")).unwrap();

    let app_id = "0123456789abcdef0123456789abcdef";
    let good = json!({
        "v": 1, "id": app_id, "runtime": rt.to_str().unwrap(), "home": home.to_str().unwrap(),
        "wayland": "wayland-1", "sway": "sway-ipc.sock", "dbus": "bus",
        "display": ":1", "scope": format!("cua-{app_id}.scope"),
    });
    let parsed = validate_app_env(&serde_json::to_vec(&good).unwrap()).unwrap();
    assert_eq!(parsed.display.as_deref(), Some(":1"));

    for mut bad in [
        {
            let mut m = good.clone();
            m["v"] = json!(true);
            m
        },
        {
            let mut m = good.clone();
            m["v"] = json!(2);
            m
        },
        {
            let mut m = good.clone();
            m.as_object_mut().unwrap().remove("scope");
            m
        },
        {
            let mut m = good.clone();
            m["scope"] = json!("cua-wrong.scope");
            m
        },
        {
            let mut m = good.clone();
            m["display"] = json!("bad");
            m
        },
        {
            let mut m = good.clone();
            m["wayland"] = json!("../escape");
            m
        },
    ] {
        let _ = &mut bad;
        assert!(validate_app_env(&serde_json::to_vec(&bad).unwrap()).is_err());
    }

    let mut base = EnvMap::new();
    base.insert("PATH".into(), "/usr/bin".into());
    base.insert("HTTP_PROXY".into(), "http://bad".into());
    let genv = build_guest_env(
        &rt,
        &home,
        None,
        "bus",
        Some(&rt.join("wayland-1")),
        Some(&rt.join("sway-ipc.sock")),
        Some(":1"),
        Some(app_id),
        Some(&base),
    )
    .unwrap();
    assert!(!genv.contains_key(OsStr::new("HTTP_PROXY")));
    assert!(!genv.contains_key(OsStr::new("GDK_BACKEND")));
    assert_eq!(genv.get(OsStr::new("DISPLAY")), Some(&OsString::from(":1")));

    // ELF64 PT_INTERP + cap drop + --unsupported-gpu on both paths + xattr ENOSYS fail-closed.
    let fake_ld = td.path().join("ld-linux.so");
    fs::write(&fake_ld, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_ld, fs::Permissions::from_mode(0o755)).unwrap();
    let fake_sway = td.path().join("fake-sway");
    let mut interp_bytes = fake_ld.as_os_str().as_bytes().to_vec();
    interp_bytes.push(0);
    fs::write(&fake_sway, fake_elf64(&interp_bytes)).unwrap();
    fs::set_permissions(&fake_sway, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(read_elf64_pt_interp(&fake_sway), Some(fake_ld.clone()));

    let argv_nocap =
        sway_launch_argv_with(&fake_sway, &base, uid, true, |_, _| Ok(false), |_, _| Ok(())).unwrap();
    assert_eq!(
        argv_nocap,
        vec![fs::canonicalize(&fake_sway).unwrap().into_os_string(), OsString::from("--unsupported-gpu")]
    );
    let argv_cap =
        sway_launch_argv_with(&fake_sway, &base, uid, true, |_, _| Ok(true), |_, _| Ok(())).unwrap();
    assert_eq!(
        argv_cap,
        vec![
            fs::canonicalize(&fake_ld).unwrap().into_os_string(),
            OsString::from("--argv0"),
            OsString::from("sway"),
            fs::canonicalize(&fake_sway).unwrap().into_os_string(),
            OsString::from("--unsupported-gpu"),
        ]
    );

    assert!(has_file_capabilities_with(
        &fake_sway,
        true,
        |_| Err(std::io::Error::from_raw_os_error(libc::ENOSYS)),
        |_| Err(std::io::Error::from_raw_os_error(libc::ENOSYS)),
    )
    .is_err());
    assert!(!has_file_capabilities_with(
        &fake_sway,
        false,
        |_| Err(std::io::Error::from_raw_os_error(libc::ENOSYS)),
        |_| Err(std::io::Error::from_raw_os_error(libc::ENOSYS)),
    )
    .unwrap());

    // Size, memory limit, chords, window counting, tablet stroke parsing.
    assert_eq!(parse_size(None).unwrap(), ("1280x720".into(), 1280, 720));
    assert_eq!(parse_memory_limit("512M", false).unwrap(), ("512M".into(), 512 << 20));
    assert_eq!(parse_memory_limit("0", true).unwrap(), ("0".into(), 0));
    assert!(parse_memory_limit("0", false).is_err());
    assert_eq!(parse_chord("ctrl+enter", false).unwrap(), vec!["-M", "ctrl", "-k", "Return"]);
    assert_eq!(parse_chord("super+a", true).unwrap(), vec!["Super_L+a"]);

    let tree = json!({
        "type": "root",
        "nodes": [{
            "type": "output",
            "nodes": [{
                "type": "workspace",
                "nodes": [{"type": "con", "id": 7, "pid": 123}],
                "floating_nodes": [{"type": "floating_con", "id": 8, "window": 99}]
            }]
        }]
    });
    assert_eq!(count_sway_windows(&tree).unwrap(), 2);
    assert!(count_sway_windows(
        &json!({"type": "root", "nodes": [{"type": "output", "pid": 1, "nodes": []}]})
    )
    .is_err());

    assert!(parse_stroke(r#"{"eraser":false,"samples":[[0,10,20,0.5,-10,15]]}"#, 100, 100).is_ok());
    assert!(parse_stroke(r#"{"eraser":false,"samples":[]}"#, 100, 100).is_err());
    assert!(parse_stroke(r#"{"eraser":false,"samples":[[1,10,20,0.5,0,0]]}"#, 100, 100).is_err());
    assert!(parse_stroke(r#"{"eraser":false,"samples":[[0,100,20,0.5,0,0]]}"#, 100, 100).is_err());
    assert!(parse_stroke(r#"{"eraser":false,"samples":[[0,10,20,0.5,-65,0]]}"#, 100, 100).is_err());
}

#[test]
fn procs_stat_managed_group_tegra_zombie_retained_pidfd_and_registered_runs() {
    let td = make_temp_0755("pd-procs-");
    let uid = current_uid();

    // parse_stat with parens in comm.
    let raw = b"42 (a (weird) name) S 1 42 42 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 987654\n";
    let st = parse_stat(raw).unwrap();
    assert_eq!((st.state, st.pgrp, st.sid, st.starttime), (b'S', 42, 42, 987654));
    assert!(parse_stat(b"broken").is_none());

    // ManagedGroup waitid & lost ownership.
    let child = Command::new("/bin/sleep").arg("10").process_group(0).spawn().unwrap();
    let mut grp = ManagedGroup::from_pid(child.id() as i32);
    assert_eq!(grp.probe_ownership(), GroupState::Live);
    assert!(stop_managed_groups(
        &mut [&mut grp],
        Duration::from_millis(300),
        Instant::now() + Duration::from_secs(2)
    ));
    assert_eq!(grp.probe_ownership(), GroupState::Reaped);

    let mut child2 = Command::new("/bin/true").process_group(0).spawn().unwrap();
    let pid2 = child2.id() as i32;
    let _ = child2.wait();
    let mut grp2 = ManagedGroup::from_pid(pid2);
    assert!(!stop_managed_groups(
        &mut [&mut grp2],
        Duration::from_millis(100),
        Instant::now() + Duration::from_secs(1)
    ));
    assert!(grp2.lost_ownership);

    // stream_environ > 256 KiB and EACCES.
    let env_p = td.path().join("environ");
    let mut big = b"BIG=".to_vec();
    big.extend(std::iter::repeat_n(b'X', 300 << 10));
    big.extend_from_slice(b"\0KMSCUA_APP_ID=abc\0XDG_RUNTIME_DIR=/tmp/rt\0");
    fs::write(&env_p, &big).unwrap();
    assert_eq!(
        stream_environ_has_markers(&env_p, b"KMSCUA_APP_ID=abc", b"XDG_RUNTIME_DIR=/tmp/rt").unwrap(),
        Some(true)
    );
    assert_eq!(
        stream_environ_has_markers(&env_p, b"KMSCUA_APP_ID=other", b"XDG_RUNTIME_DIR=/tmp/rt").unwrap(),
        Some(false)
    );
    if uid != 0 {
        fs::set_permissions(&env_p, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(stream_environ_has_markers(&env_p, b"KMSCUA_APP_ID=abc", b"XDG_RUNTIME_DIR=/tmp/rt").is_err());
        fs::set_permissions(&env_p, fs::Permissions::from_mode(0o600)).unwrap();
    }

    // Linux 5.15 Tegra zombie EACCES vs POLLIN vs ESRCH vs live_siblings vs live EACCES.
    let proc_root = td.path().join("proc");
    let p500 = proc_root.join("500");
    fs::create_dir_all(&p500).unwrap();
    fs::write(p500.join("stat"), fake_stat(500, 'Z', 100, 100, 111)).unwrap();
    fs::write(p500.join("environ"), b"").unwrap();
    fs::set_permissions(p500.join("environ"), fs::Permissions::from_mode(0o000)).unwrap();

    struct EsrchPidfd;
    impl PidfdBackend for EsrchPidfd {
        fn pidfd_open(&self, _: i32) -> std::io::Result<OwnedFd> {
            Err(std::io::Error::from_raw_os_error(libc::ESRCH))
        }
        fn pidfd_send_signal(&self, _: BorrowedFd<'_>, _: i32) -> std::io::Result<()> {
            Ok(())
        }
        fn pidfd_poll_revents(&self, _: BorrowedFd<'_>) -> std::io::Result<PollFlags> {
            Ok(PollFlags::empty())
        }
    }
    let se_esrch = SysEnv {
        proc_root: proc_root.clone(),
        cgroup_root: td.path().join("cg"),
        uid: Some(uid),
        pidfd: Some(Arc::new(EsrchPidfd)),
        is_real_proc: false,
    };
    assert_eq!(classify_zombie_thread_group(500, b"111", uid, &se_esrch, true).unwrap(), ZombieClass::Dead);
    assert_eq!(
        match_session_orphan(
            500,
            uid,
            b"KMSCUA_APP_ID=a",
            b"XDG_RUNTIME_DIR=/r",
            None,
            None,
            None,
            &se_esrch,
            true
        )
        .unwrap(),
        None
    );

    struct FixedPollPidfd(PollFlags);
    impl PidfdBackend for FixedPollPidfd {
        fn pidfd_open(&self, _: i32) -> std::io::Result<OwnedFd> {
            let (r, _w) = make_pipe();
            Ok(r)
        }
        fn pidfd_send_signal(&self, _: BorrowedFd<'_>, _: i32) -> std::io::Result<()> {
            Ok(())
        }
        fn pidfd_poll_revents(&self, _: BorrowedFd<'_>) -> std::io::Result<PollFlags> {
            Ok(self.0)
        }
    }
    let se_ready = SysEnv {
        proc_root: proc_root.clone(),
        cgroup_root: td.path().join("cg"),
        uid: Some(uid),
        pidfd: Some(Arc::new(FixedPollPidfd(PollFlags::IN))),
        is_real_proc: false,
    };
    assert_eq!(classify_zombie_thread_group(500, b"111", uid, &se_ready, true).unwrap(), ZombieClass::Dead);

    let se_live = SysEnv {
        proc_root: proc_root.clone(),
        cgroup_root: td.path().join("cg"),
        uid: Some(uid),
        pidfd: Some(Arc::new(FixedPollPidfd(PollFlags::empty()))),
        is_real_proc: false,
    };
    assert_eq!(
        classify_zombie_thread_group(500, b"111", uid, &se_live, true).unwrap(),
        ZombieClass::LiveSiblings
    );
    assert!(match_session_orphan(
        500,
        uid,
        b"KMSCUA_APP_ID=a",
        b"XDG_RUNTIME_DIR=/r",
        None,
        None,
        None,
        &se_live,
        true
    )
    .is_err());

    // Live non-zombie with EACCES fails closed.
    let p501 = proc_root.join("501");
    fs::create_dir(&p501).unwrap();
    fs::write(p501.join("stat"), fake_stat(501, 'S', 100, 100, 222)).unwrap();
    fs::write(p501.join("environ"), b"").unwrap();
    fs::set_permissions(p501.join("environ"), fs::Permissions::from_mode(0o000)).unwrap();
    if uid != 0 {
        assert!(match_session_orphan(
            501,
            uid,
            b"KMSCUA_APP_ID=a",
            b"XDG_RUNTIME_DIR=/r",
            None,
            None,
            None,
            &se_esrch,
            true
        )
        .is_err());
    }
    fs::set_permissions(p500.join("environ"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(p501.join("environ"), fs::Permissions::from_mode(0o600)).unwrap();

    // Retained pidfd kills target even after it clears environ on SIGTERM.
    let proc_sw = td.path().join("proc-sweep");
    let p777 = proc_sw.join("777");
    fs::create_dir_all(&p777).unwrap();
    fs::write(p777.join("stat"), fake_stat(777, 'S', 100, 100, 555)).unwrap();
    fs::write(p777.join("environ"), b"KMSCUA_APP_ID=sess1\0XDG_RUNTIME_DIR=/tmp/r1\0").unwrap();

    struct SweepMock {
        pdir: PathBuf,
        signals: Mutex<Vec<i32>>,
        dead: Mutex<bool>,
    }
    impl PidfdBackend for SweepMock {
        fn pidfd_open(&self, pid: i32) -> std::io::Result<OwnedFd> {
            assert_eq!(pid, 777);
            let (r, _w) = make_pipe();
            Ok(r)
        }
        fn pidfd_send_signal(&self, _: BorrowedFd<'_>, sig: i32) -> std::io::Result<()> {
            self.signals.lock().unwrap().push(sig);
            if sig == libc::SIGTERM {
                fs::write(self.pdir.join("environ"), b"CLEARED=1\0").unwrap();
            } else if sig == libc::SIGKILL {
                *self.dead.lock().unwrap() = true;
                let _ = fs::remove_dir_all(&self.pdir);
            }
            Ok(())
        }
        fn pidfd_poll_revents(&self, _: BorrowedFd<'_>) -> std::io::Result<PollFlags> {
            Ok(if *self.dead.lock().unwrap() { PollFlags::IN } else { PollFlags::empty() })
        }
    }
    let sw_mock =
        Arc::new(SweepMock { pdir: p777, signals: Mutex::new(Vec::new()), dead: Mutex::new(false) });
    let se_sw = SysEnv {
        proc_root: proc_sw,
        cgroup_root: td.path().join("cg"),
        uid: Some(uid),
        pidfd: Some(sw_mock.clone()),
        is_real_proc: false,
    };
    assert!(sweep_session_orphans(
        "sess1",
        Path::new("/tmp/r1"),
        &HashSet::new(),
        None,
        None,
        None,
        Duration::from_millis(50),
        Instant::now() + Duration::from_secs(2),
        &se_sw,
        true,
    ));
    let sent = sw_mock.signals.lock().unwrap().clone();
    assert!(sent.contains(&libc::SIGTERM) && sent.contains(&libc::SIGKILL));

    // RegisteredRuns live handshake + stop_all on a pure-Rust child process (zero Python).
    let sock_p = td.path().join("reg.sock");
    let listener = UnixListener::bind(&sock_p).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut peer = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "private_host::tests::registered_runs_peer_helper", "--ignored"])
        .env("KMSCUA_TEST_REG_SOCK", &sock_p)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let accept_dl = Instant::now() + Duration::from_secs(5);
    let srv_s = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if let Some(st) = peer.try_wait().unwrap() {
                    panic!("registered_runs peer helper exited early: {st}");
                }
                assert!(Instant::now() < accept_dl, "timed out accepting registered_runs peer");
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("accept failed: {e}"),
        }
    };
    let stop = StopControl::new_uninstalled().unwrap();
    let sys = SysEnv::default();
    let mut regs = RegisteredRuns::new();
    regs.register(&srv_s, None, &stop, &sys).unwrap();
    assert!(regs.stop_all(Duration::from_millis(300), Instant::now() + Duration::from_secs(2), &sys));
    let _ = peer.wait();

    // EofMonitor triggers StopControl::eof_seen without mutating O_NONBLOCK on the pipe.
    let (r_fd, w_fd) = make_pipe();
    let r_dup = rustix::io::fcntl_dupfd_cloexec(&r_fd, 0).unwrap();
    let fl_before = rustix::fs::fcntl_getfl(&r_dup).unwrap();
    let stop_eof = StopControl::new_uninstalled().unwrap();
    let mut mon = EofMonitor::spawn(r_fd, stop_eof.clone()).unwrap();
    let fl_after = rustix::fs::fcntl_getfl(&r_dup).unwrap();
    assert_eq!(fl_before, fl_after, "EofMonitor must not mutate O_NONBLOCK on caller FD");
    assert!(!stop_eof.is_stopping());
    drop(w_fd);
    let until = Instant::now() + Duration::from_secs(2);
    while !stop_eof.is_stopping() && Instant::now() < until {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(stop_eof.eof_seen());
    assert_eq!(stop_eof.stop_exit_code(), 0);
    mon.close();
}

#[test]
#[ignore]
fn registered_runs_peer_helper() {
    let Some(sock) = std::env::var_os("KMSCUA_TEST_REG_SOCK") else {
        return;
    };
    let mut s = UnixStream::connect(Path::new(&sock)).unwrap();
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while s.read_exact(&mut byte).is_ok() {
        buf.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    if buf.len() > 1 {
        let _ = s.write_all(&buf[1..]);
        let _ = s.shutdown(std::net::Shutdown::Write);
    }
    thread::sleep(Duration::from_secs(30));
}

#[test]
fn scope_limits_join_relay_fd_transfer_and_outer_death_cleanup() {
    let td = make_temp_0755("pd-scope-");
    let uid = current_uid();

    // 1. verify_scope_limits capped & uncapped.
    let proc_r = td.path().join("proc");
    let cg_r = td.path().join("cg");
    fs::create_dir_all(proc_r.join("self")).unwrap();
    let unit = "cua-0123456789abcdef0123456789abcdef.scope";
    let rel = format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{unit}");
    fs::write(proc_r.join("self/cgroup"), format!("0::{rel}\n")).unwrap();
    let cg_dir = cg_r.join(rel.trim_start_matches('/'));
    fs::create_dir_all(&cg_dir).unwrap();
    fs::write(cg_dir.join("memory.max"), format!("{}\n", 512u64 << 20)).unwrap();
    fs::write(cg_dir.join("memory.swap.max"), "0\n").unwrap();
    let se = SysEnv {
        proc_root: proc_r.clone(),
        cgroup_root: cg_r.clone(),
        uid: Some(uid),
        pidfd: None,
        is_real_proc: false,
    };

    assert_eq!(
        verify_scope_limits(unit, Some(512 << 20), Some(0), None, &se).unwrap(),
        (rel.clone(), Some(512 << 20), Some(0))
    );
    assert!(verify_scope_limits(unit, Some(256 << 20), Some(0), None, &se).is_err());
    assert!(verify_scope_limits(unit, None, None, None, &se).is_err());
    fs::write(cg_dir.join("memory.max"), "max\n").unwrap();
    assert_eq!(verify_scope_limits(unit, None, None, None, &se).unwrap(), (rel.clone(), None, None));
    assert!(verify_scope_limits(unit, Some(512 << 20), None, None, &se).is_err());

    // 2. join_verified_scope & scope_is_empty.
    fs::create_dir_all(proc_r.join("4242")).unwrap();
    fs::write(proc_r.join("4242/cgroup"), format!("0::{rel}\n")).unwrap();
    fs::write(cg_dir.join("cgroup.procs"), "").unwrap();
    let s0 = open_session_dir(&td.path().join("sjoin"), true, true, true).unwrap();
    let (_cs0, cp0) = bind_pinned_socket(&s0, "control.sock", SocketType::STREAM).unwrap();
    join_verified_scope(unit, 4242, &cp0, Some(false), &se).unwrap();
    fs::write(cg_dir.join("cgroup.events"), "populated 1\n").unwrap();
    fs::write(cg_dir.join("cgroup.procs"), "123\n").unwrap();
    assert!(!scope_is_empty(&cg_dir));
    fs::write(cg_dir.join("cgroup.events"), "populated 0\n").unwrap();
    fs::write(cg_dir.join("cgroup.procs"), "").unwrap();
    assert!(scope_is_empty(&cg_dir));
    assert!(cleanup_verified_scope(
        Some(unit),
        Some(&cg_dir),
        Path::new("/bin/true"),
        None,
        Instant::now() + Duration::from_secs(1)
    ));

    // 3. SEQPACKET relay FD transfer + path-relay ordering + zero FD leak on error.
    let sdir = open_session_dir(&td.path().join("rs"), true, true, true).unwrap();
    let rt = open_session_dir(&td.path().join("rrt"), true, true, false).unwrap();
    let home = open_session_dir(&td.path().join("rhome"), true, true, false).unwrap();
    let (cs, cp) = bind_pinned_socket(&sdir, "control.sock", SocketType::STREAM).unwrap();
    let (ps, pp) = bind_pinned_socket(&sdir, "preview.sock", SocketType::STREAM).unwrap();
    let (rl, mut rpin) = bind_pinned_socket(&rt, ".relay-test.sock", SocketType::SEQPACKET).unwrap();
    let one: libc::c_int = 1;
    unsafe {
        libc::setsockopt(
            rl.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            (&one as *const libc::c_int).cast(),
            4,
        );
    }
    listen(&rl, 1).unwrap();

    let ack_json = serde_json::to_vec(&json!({
        "type": "ack",
        "dir": sdir.path.to_str().unwrap(), "dir_id": [sdir.dev, sdir.ino],
        "session_created": false,
        "control_id": [cp.dev, cp.ino], "preview_id": [pp.dev, pp.ino],
        "runtime": rt.path.to_str().unwrap(), "runtime_id": [rt.dev, rt.ino],
        "home": home.path.to_str().unwrap(), "home_id": [home.dev, home.ino],
    }))
    .unwrap();
    let cs_fd = cs.as_raw_fd();
    let ps_fd = ps.as_raw_fd();
    let rpin_path = rpin.path.clone();
    let rpin_id = [rpin.dev, rpin.ino];

    let resp = thread::spawn(move || {
        let conn_raw = unsafe {
            libc::accept4(rl.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC)
        };
        assert!(conn_raw >= 0);
        let conn = unsafe { OwnedFd::from_raw_fd(conn_raw) };
        drop(rl);
        let mut buf = [0u8; 4096];
        let n = unsafe { libc::recv(conn.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        let hello: Value = serde_json::from_slice(&buf[..n as usize]).unwrap();
        assert_eq!(hello["token"], "tok_path_1234567");
        // Deferred unlink AFTER hello!
        assert!(rpin.unlink_if_same().unwrap());
        let fds = [cs_fd, ps_fd];
        let fds_len = std::mem::size_of_val(&fds);
        let cspace = unsafe { libc::CMSG_SPACE(fds_len as u32) } as usize;
        let mut cbuf = vec![0usize; cspace.div_ceil(std::mem::size_of::<usize>())];
        let mut iov =
            libc::iovec { iov_base: ack_json.as_ptr() as *mut libc::c_void, iov_len: ack_json.len() };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = cspace;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fds_len as u32) as usize;
            std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(cmsg), fds_len);
            assert!(libc::sendmsg(conn.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) > 0);
        }
    });

    let inner_sock = connect_pinned_seqpacket_relay(&rpin_path, rpin_id).unwrap();
    let stop = StopControl::new_uninstalled().unwrap();
    let got = receive_relay_handles(inner_sock.as_fd(), "tok_path_1234567", "cua-p.scope", &stop).unwrap();
    resp.join().unwrap();
    assert_eq!(got.dirs.session_dir.path, sdir.path);
    assert!(!got.dirs.session_created);
    assert!(!rpin_path.exists());

    let ready = build_ready_line(&sdir, cp.dev, cp.ino, 640, 480, false, true).unwrap();
    assert_eq!(validate_inner_ready_line(&ready, &sdir, &cp, 640, 480, false, true).unwrap(), ready);

    // Invalid FD count (1 FD instead of 2) closes received FD without leaking!
    let (o2, i2) =
        socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None).unwrap();
    let fds_before = fs::read_dir("/proc/self/fd").unwrap().count();
    let bad_t = thread::spawn(move || {
        let mut b = [0u8; 1024];
        let _ = unsafe { libc::recv(o2.as_raw_fd(), b.as_mut_ptr().cast(), b.len(), 0) };
        let body = b"{\"type\":\"ack\"}";
        let fds = [cs_fd];
        let fds_len = std::mem::size_of_val(&fds);
        let cspace = unsafe { libc::CMSG_SPACE(fds_len as u32) } as usize;
        let mut cbuf = vec![0usize; cspace.div_ceil(std::mem::size_of::<usize>())];
        let mut iov = libc::iovec { iov_base: body.as_ptr() as *mut libc::c_void, iov_len: body.len() };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = cspace;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fds_len as u32) as usize;
            std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(cmsg), fds_len);
            let _ = libc::sendmsg(o2.as_raw_fd(), &msg, libc::MSG_NOSIGNAL);
        }
    });
    assert!(receive_relay_handles(i2.as_fd(), "tok", "u", &stop).is_err());
    bad_t.join().unwrap();
    drop(i2);
    // Allow +/-0 exact count after dropping temporary i2 (o2 was dropped in bad_t).
    assert!(fs::read_dir("/proc/self/fd").unwrap().count() <= fds_before);

    // 4. cleanup_borrowed_if_outer_dead: respects active outer lock; cleans up after outer releases lock.
    let mut b1 = BorrowedDirs {
        session_dir: open_session_dir(&sdir.path, false, false, true).unwrap(),
        runtime_dir: open_session_dir(&rt.path, false, false, false).unwrap(),
        home_dir: open_session_dir(&home.path, false, false, false).unwrap(),
        control_pin: open_pinned_socket(&sdir, "control.sock").unwrap(),
        preview_pin: open_pinned_socket(&sdir, "preview.sock").unwrap(),
        session_created: true,
    };
    let mut tr1 = FsCleanupTracker::new();
    cleanup_borrowed_if_outer_dead(&mut b1, &mut tr1);
    assert!(tr1.finish(true, false).is_ok());
    assert!(sdir.path.join("control.sock").exists() && rt.path.exists() && home.path.exists());

    // Release outer locks -> inner cleans sockets, rt, home, preserving caller dir when session_created=false.
    let (sp, rtp, hp) = (sdir.path.clone(), rt.path.clone(), home.path.clone());
    drop(got);
    drop(cp);
    drop(pp);
    drop(cs);
    drop(ps);
    drop(sdir);
    drop(rt);
    drop(home);

    let sd_reopen = open_session_dir(&sp, false, false, true).unwrap();
    let mut b2 = BorrowedDirs {
        control_pin: open_pinned_socket(&sd_reopen, "control.sock").unwrap(),
        preview_pin: open_pinned_socket(&sd_reopen, "preview.sock").unwrap(),
        session_dir: sd_reopen,
        runtime_dir: open_session_dir(&rtp, false, false, false).unwrap(),
        home_dir: open_session_dir(&hp, false, false, false).unwrap(),
        session_created: false,
    };
    let mut tr2 = FsCleanupTracker::new();
    cleanup_borrowed_if_outer_dead(&mut b2, &mut tr2);
    assert!(tr2.finish(true, false).is_ok());
    assert!(sp.is_dir());
    assert!(!sp.join("control.sock").exists() && !sp.join("preview.sock").exists());
    assert!(!rtp.exists() && !hp.exists());

    // 5. Split-lock outer-death takeover: session_dir lock released while HOME lock remains
    //    held on a separate open file description -> refuses to delete locked HOME AND tracks error.
    let s3 = open_session_dir(&td.path().join("split-s"), true, true, true).unwrap();
    let rt3 = open_session_dir(&td.path().join("split-rt"), true, true, false).unwrap();
    let h3_held_lock = open_session_dir(&td.path().join("split-home"), true, true, false).unwrap();
    fs::write(h3_held_lock.path.join("keep.txt"), "held").unwrap();
    let (_cs3, _cp3) = bind_pinned_socket(&s3, "control.sock", SocketType::STREAM).unwrap();
    let (_ps3, _pp3) = bind_pinned_socket(&s3, "preview.sock", SocketType::STREAM).unwrap();
    let (sp3, rtp3, hp3) = (s3.path.clone(), rt3.path.clone(), h3_held_lock.path.clone());
    drop(_cp3);
    drop(_pp3);
    drop(_cs3);
    drop(_ps3);
    drop(s3);
    drop(rt3);
    // Notice `h3_held_lock` stays open & locked on its separate open file description!
    let sd3 = open_session_dir(&sp3, false, false, true).unwrap();
    let mut b3 = BorrowedDirs {
        control_pin: open_pinned_socket(&sd3, "control.sock").unwrap(),
        preview_pin: open_pinned_socket(&sd3, "preview.sock").unwrap(),
        session_dir: sd3,
        runtime_dir: open_session_dir(&rtp3, false, false, false).unwrap(),
        home_dir: open_session_dir(&hp3, false, false, false).unwrap(),
        session_created: true,
    };
    let mut tr3 = FsCleanupTracker::new();
    cleanup_borrowed_if_outer_dead(&mut b3, &mut tr3);
    let err3 = tr3.finish(true, false).expect_err("contended HOME lock during takeover must fail");
    assert!(err3.to_string().contains("home_dir"), "{err3:#}");
    assert!(!sp3.exists() && !rtp3.exists());
    assert!(hp3.join("keep.txt").is_file(), "locked HOME must not be deleted");
    drop(h3_held_lock);

    // 6. Contended session_dir lock still attempts independent nonblocking cleanup of unlocked aux dirs.
    let s4_held = open_session_dir(&td.path().join("split-s4"), true, true, true).unwrap();
    let rt4 = open_session_dir(&td.path().join("split-rt4"), true, true, false).unwrap();
    let h4_held = open_session_dir(&td.path().join("split-h4"), true, true, false).unwrap();
    let (_cs4, _cp4) = bind_pinned_socket(&s4_held, "control.sock", SocketType::STREAM).unwrap();
    let (_ps4, _pp4) = bind_pinned_socket(&s4_held, "preview.sock", SocketType::STREAM).unwrap();
    let (sp4, rtp4, hp4) = (s4_held.path.clone(), rt4.path.clone(), h4_held.path.clone());
    drop(rt4);
    let sd4 = open_session_dir(&sp4, false, false, true).unwrap();
    let mut b4 = BorrowedDirs {
        control_pin: open_pinned_socket(&sd4, "control.sock").unwrap(),
        preview_pin: open_pinned_socket(&sd4, "preview.sock").unwrap(),
        session_dir: sd4,
        runtime_dir: open_session_dir(&rtp4, false, false, false).unwrap(),
        home_dir: open_session_dir(&hp4, false, false, false).unwrap(),
        session_created: true,
    };
    let mut tr4 = FsCleanupTracker::new();
    cleanup_borrowed_if_outer_dead(&mut b4, &mut tr4);
    assert!(tr4.finish(true, false).is_ok());
    assert!(sp4.join("control.sock").exists() && hp4.exists());
    assert!(!rtp4.exists(), "unlocked runtime_dir should still be cleaned when session_dir is held");
    drop(h4_held);
    drop(s4_held);
}

#[test]
fn mode_000_subdir_cleanup_absent_checkout_non_utf8_path_and_cloexec_sweep() {
    use std::os::unix::ffi::OsStrExt;

    let td = make_temp_0755("pd-hard-");
    let uid = current_uid();

    // SF4: Mode-000 guest subdir inside HOME is restored and removed cleanly.
    let mut hdir = open_session_dir(&td.path().join("home000"), true, true, false).unwrap();
    let locked_sub = hdir.path.join("locked");
    fs::create_dir(&locked_sub).unwrap();
    fs::write(locked_sub.join("secret.txt"), "top-secret").unwrap();
    fs::write(hdir.path.join("sibling.txt"), "sib").unwrap();
    fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o000)).unwrap();
    assert!(hdir.remove_tree_if_same().unwrap());
    assert!(!hdir.path.exists());

    // SF8: Absent `private-desktop/` beside a binary named `target/release/cua` returns Ok(None).
    let fake_repo = td.path().join("standalone");
    fs::create_dir_all(fake_repo.join("target/release")).unwrap();
    let missing_deps = fake_repo.join("private-desktop/.deps/usr");
    assert_eq!(validate_local_deps_usr(Some(&missing_deps), uid).unwrap(), None);

    // SF7: Non-UTF-8 bare executable names resolve in PATH without losing raw Unix bytes.
    let bin_dir = td.path().join("rawbin");
    fs::create_dir(&bin_dir).unwrap();
    let raw_name = OsStr::from_bytes(b"tool-\xff-ok");
    let raw_exe = bin_dir.join(raw_name);
    fs::write(&raw_exe, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&raw_exe, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(which_in_path(raw_name, bin_dir.as_os_str()), Some(raw_exe));

    // B3: mark_inherited_fds_cloexec marks inheritable FDs >= 3 with FD_CLOEXEC.
    let (pr, pw) = make_pipe();
    set_cloexec(pr.as_fd(), false).unwrap();
    let fl0 = unsafe { libc::fcntl(pr.as_raw_fd(), libc::F_GETFD) };
    assert_eq!(fl0 & libc::FD_CLOEXEC, 0);
    mark_inherited_fds_cloexec(pr.as_raw_fd() as u32).unwrap();
    let fl1 = unsafe { libc::fcntl(pr.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(fl1 & libc::FD_CLOEXEC, 0);
    drop(pr);
    drop(pw);
}

#[test]
fn pointer_sync_tokens_press_timeout_release_retire_and_scroll_overflow() {
    use super::pointer::Pointer;

    // Minimal Wayland wire helper: encode header (obj_id, (len<<16)|opcode) + u32 args.
    fn send_wl(s: &mut UnixStream, obj: u32, opcode: u16, words: &[u32]) {
        let len = (8 + words.len() * 4) as u32;
        let mut msg = Vec::with_capacity(len as usize);
        msg.extend_from_slice(&obj.to_ne_bytes());
        msg.extend_from_slice(&((len << 16) | (opcode as u32)).to_ne_bytes());
        for w in words {
            msg.extend_from_slice(&w.to_ne_bytes());
        }
        let _ = s.write_all(&msg);
    }

    fn send_wl_global(s: &mut UnixStream, registry_id: u32, name: u32, iface: &str, version: u32) {
        let mut bytes = iface.as_bytes().to_vec();
        bytes.push(0);
        let str_len = bytes.len() as u32;
        while bytes.len() % 4 != 0 {
            bytes.push(0);
        }
        let mut words = Vec::with_capacity(3 + bytes.len() / 4);
        words.push(name);
        words.push(str_len);
        for chunk in bytes.chunks_exact(4) {
            words.push(u32::from_ne_bytes(chunk.try_into().unwrap()));
        }
        words.push(version);
        send_wl(s, registry_id, 0, &words);
    }

    // Mode 0: normal + delay ONLY first press sync past normal_timeout, then deliver both press + release.
    // Mode 1: stall BOTH press and release sync past deadlines -> retire pointer connection.
    for mode in [0u8, 1u8] {
        let td = make_temp_0755("pd-ptr-");
        let sock_p = td.path().join("wl-mock");
        let listener = UnixListener::bind(&sock_p).unwrap();
        let events = Arc::new(Mutex::new(Vec::<(u32, u32)>::new()));
        let ev_srv = events.clone();

        let srv = thread::spawn(move || {
            let (mut cli, _) = listener.accept().unwrap();
            let mut reg_id = 0u32;
            let mut mgr_id = 0u32;
            let mut ptr_id = 0u32;
            let mut pending_press_cb: Option<u32> = None;
            let mut saw_press = false;
            let mut hdr = [0u8; 8];
            while cli.read_exact(&mut hdr).is_ok() {
                let obj = u32::from_ne_bytes(hdr[0..4].try_into().unwrap());
                let size_op = u32::from_ne_bytes(hdr[4..8].try_into().unwrap());
                let size = (size_op >> 16) as usize;
                let op = (size_op & 0xffff) as u16;
                let mut payload = vec![0u8; size.saturating_sub(8)];
                if !payload.is_empty() && cli.read_exact(&mut payload).is_err() {
                    break;
                }
                let u32_at = |off: usize| u32::from_ne_bytes(payload[off..off + 4].try_into().unwrap());
                if obj == 1 && op == 1 {
                    // wl_display.get_registry(new_id)
                    reg_id = u32_at(0);
                    send_wl_global(&mut cli, reg_id, 1, "zwlr_virtual_pointer_manager_v1", 1);
                } else if obj == 1 && op == 0 {
                    // wl_display.sync(callback_id)
                    let cb = u32_at(0);
                    if saw_press && pending_press_cb.is_none() {
                        // Delay ONLY this press sync past normal_timeout (120ms)!
                        saw_press = false;
                        pending_press_cb = Some(cb);
                        if mode == 1 {
                            thread::sleep(Duration::from_millis(450));
                        }
                    } else if let Some(old_cb) = pending_press_cb.take() {
                        // Now we received the release sync! Deliver the STALE press callback first,
                        // pause briefly, then deliver the release callback (mode 0) or stall (mode 1).
                        send_wl(&mut cli, old_cb, 0, &[0]);
                        send_wl(&mut cli, 1, 1, &[old_cb]); // wl_display.delete_id
                        if mode == 0 {
                            thread::sleep(Duration::from_millis(25));
                            send_wl(&mut cli, cb, 0, &[0]);
                            send_wl(&mut cli, 1, 1, &[cb]);
                        }
                    } else {
                        send_wl(&mut cli, cb, 0, &[0]);
                        send_wl(&mut cli, 1, 1, &[cb]);
                    }
                } else if obj == reg_id && op == 0 {
                    // wl_registry.bind(name, iface_str, version, new_id)
                    let slen = u32_at(4) as usize;
                    let padded = (slen + 3) & !3;
                    mgr_id = u32_at(8 + padded + 4);
                } else if obj == mgr_id && op == 0 {
                    // create_virtual_pointer(seat, new_id)
                    ptr_id = u32_at(4);
                } else if obj == ptr_id && op == 2 {
                    // button(time, button, state): state 1=pressed, 0=released
                    let btn = u32_at(4);
                    let st = u32_at(8);
                    ev_srv.lock().unwrap().push((btn, st));
                    if st == 1 {
                        saw_press = true;
                    }
                }
            }
        });

        let stop = StopControl::new_uninstalled().unwrap();
        let ptr = Pointer::connect_with_timeouts(
            sock_p,
            640,
            480,
            Duration::from_millis(120),
            Duration::from_millis(180),
            stop,
        )
        .unwrap();

        // SF3: i32::MIN scroll must reject cleanly without panic/bypass, leaving pointer alive.
        assert!(ptr.scroll(10, 10, i32::MIN, 0).is_err());
        assert!(ptr.scroll(10, 10, 0, i32::MIN).is_err());
        ptr.move_to(20, 20).unwrap();

        // B4: press sync times out -> guaranteed release runs with fresh token.
        assert!(ptr.click(30, 30, "left", 1).is_err());
        if mode == 0 {
            let log = events.lock().unwrap().clone();
            assert_eq!(log, vec![(272, 1), (272, 0)], "timed-out press must still release button");
            // Connection stayed healthy because release was confirmed!
            ptr.move_to(40, 40).unwrap();
        } else {
            // Unconfirmed release retires pointer; subsequent move fails closed!
            let err = ptr.move_to(40, 40).unwrap_err();
            assert!(err.to_string().contains("unconfirmed button release"), "{err:#}");
        }
        drop(ptr);
        let _ = srv.join();
    }
}

#[test]
fn control_protocol_wait_and_info_roundtrip() {
    let td = make_temp_0755("pd-ctrl-");
    let sdir = td.path().join("sess");
    fs::create_dir(&sdir).unwrap();
    fs::set_permissions(&sdir, fs::Permissions::from_mode(0o700)).unwrap();
    let sock_p = sdir.join("control.sock");
    let listener = UnixListener::bind(&sock_p).unwrap();
    fs::set_permissions(&sock_p, fs::Permissions::from_mode(0o600)).unwrap();

    let h = thread::spawn(move || {
        for _ in 0..2 {
            let (mut cli, _) = listener.accept().unwrap();
            let mut body = Vec::new();
            cli.read_to_end(&mut body).unwrap();
            let args: Vec<String> = serde_json::from_slice(&body).unwrap();
            match args[0].as_str() {
                "info" => cli.write_all(b"+{\"backend\":\"sway\",\"width\":640,\"height\":480}\n").unwrap(),
                _ => cli.write_all(b"-invalid private desktop command or arguments").unwrap(),
            }
        }
    });

    assert_eq!(super::control(&sdir, &[OsString::from("wait")]).unwrap(), 0);
    assert!(super::control(&sdir, &[OsString::from("unknown")]).is_err());
    h.join().unwrap();
}
