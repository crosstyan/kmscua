use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use rustix::event::PollFlags;
use rustix::fs::{flock, fstat, open, FileType, FlockOperation, Mode, OFlags};
use rustix::net::{
    connect, listen, socket_with, socketpair, AddressFamily, SocketAddrUnix, SocketFlags, SocketType,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::paths::{
    allocate_lazy_session_dir, allocate_runtime_and_home, bind_pinned_socket, current_uid, diag,
    normalize_no_resolve, open_pinned_socket, open_session_dir, peer_cred, random_hex, set_cloexec,
    set_nonblocking, validate_ancestors, OwnedDir, PinnedSocket, VerifiedExe,
};
use super::procs::{
    configure_child_pre_exec, is_aborted, parse_stat, poll_with_stop, read_bounded, read_unified_cgroup,
    StopControl, SysEnv,
};
use super::server::{run_interruptible, FsCleanupTracker};
use super::sway::{new_app_id, raise_oom_score_adj, which_in_path, EnvMap};
use super::ReadyRecord;

pub const SCOPE_BOOT_ENV: &str = "_KMSCUA_SCOPE_BOOT";
pub const MAX_READY_LINE_BYTES: usize = 4096;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopeBoot {
    pub mode: String,
    pub id: String,
    pub unit: String,
    pub max_bytes: Option<u64>,
    pub swap_bytes: Option<u64>,
    pub token: String,
    pub arm_eof: bool,
    pub send_ready: bool,
    #[serde(default)]
    pub relay_fd: Option<i32>,
    #[serde(default)]
    pub relay_path: Option<String>,
    #[serde(default)]
    pub relay_id: Option<[u64; 2]>,
    pub expected_exe_dev: u64,
    pub expected_exe_ino: u64,
}

pub struct BorrowedDirs {
    pub session_dir: OwnedDir,
    pub runtime_dir: OwnedDir,
    pub home_dir: OwnedDir,
    pub control_pin: PinnedSocket,
    pub preview_pin: PinnedSocket,
    pub session_created: bool,
}

pub struct BorrowedHandles {
    pub dirs: BorrowedDirs,
    pub control_sock: OwnedFd,
    pub preview_sock: OwnedFd,
}

pub fn verify_scope_limits(
    unit: &str,
    want_max: Option<u64>,
    want_swap: Option<u64>,
    pid: Option<i32>,
    sys: &SysEnv,
) -> Result<(String, Option<u64>, Option<u64>)> {
    let rel = read_unified_cgroup(pid, sys)?;
    ensure!(
        Path::new(&rel).file_name().and_then(OsStr::to_str) == Some(unit),
        "process is not inside expected scope {unit} (got {rel})"
    );
    let cg_dir = sys.cgroup_root.join(rel.trim_start_matches('/'));
    ensure!(cg_dir.is_dir(), "scope cgroup directory missing: {}", cg_dir.display());
    let Some(w_max) = want_max else {
        ensure!(want_swap.is_none(), "scope memory.swap.max requires memory.max");
        match fs::read_to_string(cg_dir.join("memory.max")) {
            Ok(raw) => {
                let t = raw.trim();
                ensure!(t == "max", "uncapped scope {unit} unexpectedly enforces memory.max={t:?}");
                return Ok((rel, None, None));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok((rel, None, None)),
            Err(e) => bail!("cannot read uncapped scope memory.max: {e}"),
        }
    };
    let raw_max = fs::read_to_string(cg_dir.join("memory.max")).context("cannot read scope memory.max")?;
    let eff_max = raw_max.trim().parse::<u64>().ok().filter(|&v| v <= w_max).with_context(|| {
        format!("scope memory.max not enforced (expected <={w_max}, got {:?})", raw_max.trim())
    })?;
    let eff_swap = if let Some(w_swap) = want_swap {
        let raw_swap = fs::read_to_string(cg_dir.join("memory.swap.max"))
            .context("cannot read scope memory.swap.max")?;
        let parsed = raw_swap.trim().parse::<u64>().ok().filter(|&v| v <= w_swap).with_context(|| {
            format!("scope memory.swap.max not enforced (expected <={w_swap}, got {:?})", raw_swap.trim())
        })?;
        Some(parsed)
    } else {
        None
    };
    Ok((rel, Some(eff_max), eff_swap))
}

pub fn scope_is_empty(cg_dir: &Path) -> bool {
    match fs::symlink_metadata(cg_dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return false,
        Err(e) if e.kind() == ErrorKind::NotFound => return true,
        Err(_) => return false,
    }
    let ev = match read_bounded(&cg_dir.join("cgroup.events"), 16384, false) {
        Ok(Some(b)) => b,
        _ => return fs::symlink_metadata(cg_dir).is_err(),
    };
    let ev_s = String::from_utf8_lossy(&ev);
    let pop = ev_s.lines().find_map(|ln| {
        let mut it = ln.split_whitespace();
        match (it.next(), it.next(), it.next()) {
            (Some("populated"), Some(v), None) => Some(v),
            _ => None,
        }
    });
    if pop != Some("0") {
        return false;
    }
    match read_bounded(&cg_dir.join("cgroup.procs"), 16384, false) {
        Ok(Some(b)) => b.iter().all(|c| c.is_ascii_whitespace()),
        _ => fs::symlink_metadata(cg_dir).is_err(),
    }
}

pub fn cleanup_verified_scope(
    verified_unit: Option<&str>,
    verified_cg_dir: Option<&Path>,
    systemctl: &Path,
    saved_mask: Option<libc::sigset_t>,
    deadline: Instant,
) -> bool {
    let Some(cg_dir) = verified_cg_dir else {
        return true;
    };
    if cg_dir.is_dir() {
        let kill_knob = cg_dir.join("cgroup.kill");
        if kill_knob.is_file() {
            if let Err(e) = fs::write(&kill_knob, "1\n") {
                diag(&format!("private desktop: cgroup.kill failed on {}: {e}", cg_dir.display()));
            }
        }
        if let Some(unit) = verified_unit {
            let mut cmd = Command::new(systemctl);
            cmd.args(["--user", "--no-ask-password", "stop", unit])
                .env_remove(SCOPE_BOOT_ENV)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());
            configure_child_pre_exec(&mut cmd, saved_mask, false, None);
            let wait_lim = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(3))
                .max(Duration::from_millis(500));
            match cmd.spawn() {
                Ok(mut child) => {
                    let end = Instant::now() + wait_lim;
                    loop {
                        match child.try_wait() {
                            Ok(Some(status)) => {
                                if !status.success() && cg_dir.exists() {
                                    diag(&format!(
                                        "private desktop: systemctl stop {unit} returned {status}"
                                    ));
                                }
                                break;
                            }
                            Ok(None) if Instant::now() >= end => {
                                let _ = child.kill();
                                let _ = child.wait();
                                diag(&format!("private desktop: systemctl stop {unit} timed out"));
                                break;
                            }
                            Ok(None) => thread::sleep(Duration::from_millis(20)),
                            Err(_) => break,
                        }
                    }
                }
                Err(e) => diag(&format!("private desktop: systemctl stop {unit} failed: {e}")),
            }
        }
    }
    let settle_until = deadline.min(Instant::now() + Duration::from_millis(1500));
    while !scope_is_empty(cg_dir) {
        if Instant::now() >= settle_until {
            return scope_is_empty(cg_dir);
        }
        thread::sleep(Duration::from_millis(30));
    }
    true
}

pub fn join_verified_scope(
    expected_scope: &str,
    peer_pid: i32,
    pin: &PinnedSocket,
    memory_capped: Option<bool>,
    sys: &SysEnv,
) -> Result<()> {
    let uid = sys.eff_uid();
    ensure!(peer_pid > 0, "cannot verify scope peer PID");
    let peer_st = fs::metadata(sys.proc_root.join(peer_pid.to_string()))
        .context("private desktop peer exited before scope join")?;
    ensure!(peer_st.uid() == uid, "private desktop peer UID mismatch");
    let peer_rel = read_unified_cgroup(Some(peer_pid), sys)?;
    ensure!(
        Path::new(&peer_rel).file_name().and_then(OsStr::to_str) == Some(expected_scope),
        "private desktop peer is not in expected scope {expected_scope}"
    );
    let cg_dir = sys.cgroup_root.join(peer_rel.trim_start_matches('/'));
    let procs_file = cg_dir.join("cgroup.procs");
    ensure!(
        cg_dir.is_dir() && procs_file.is_file(),
        "delegated scope cgroup unavailable at {}",
        cg_dir.display()
    );
    let raw = match fs::read_to_string(cg_dir.join("memory.max")) {
        Ok(s) => Some(s.trim().to_owned()),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e).context("read scope memory.max"),
    };
    let eff_capped = match memory_capped {
        Some(true) => {
            let ok = raw.as_deref().and_then(|s| s.parse::<u64>().ok()).is_some_and(|v| v > 0);
            ensure!(ok, "expected numeric memory.max on capped scope {expected_scope}, got {raw:?}");
            true
        }
        Some(false) => {
            ensure!(
                matches!(raw.as_deref(), None | Some("max")),
                "expected memory.max='max' on uncapped scope {expected_scope}, got {raw:?}"
            );
            false
        }
        None => match raw.as_deref() {
            None | Some("max") => false,
            Some(s) if s.parse::<u64>().ok().is_some_and(|v| v > 0) => true,
            _ => bail!("invalid peer scope memory.max on {expected_scope}: {raw:?}"),
        },
    };

    pin.require_match("private session replaced")?;
    if read_unified_cgroup(None, sys)? != peer_rel {
        let fd = open(&procs_file, OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
            .map_err(std::io::Error::from)
            .with_context(|| format!("cannot join private desktop scope {expected_scope}"))?;
        let pid_bytes = format!("{}\n", std::process::id()).into_bytes();
        let rc = unsafe { libc::write(fd.as_raw_fd(), pid_bytes.as_ptr().cast(), pid_bytes.len()) };
        if rc != pid_bytes.len() as isize {
            let err = std::io::Error::last_os_error();
            bail!("cannot join private desktop scope {expected_scope} ({err})");
        }
        drop(fd);
        ensure!(
            read_unified_cgroup(None, sys)? == peer_rel,
            "scope migration into {expected_scope} was not applied"
        );
    }
    if eff_capped {
        raise_oom_score_adj(300);
    }
    Ok(())
}

pub fn build_ready_line(
    session_dir: &OwnedDir,
    control_dev: u64,
    control_ino: u64,
    width: u32,
    height: u32,
    tablet: bool,
    xwayland: bool,
) -> Result<Vec<u8>> {
    let dir_str = session_dir.path.to_str().context("non-UTF-8 session directory path")?.to_owned();
    let rec = ReadyRecord {
        v: 1,
        dir: dir_str,
        dir_dev: session_dir.dev,
        dir_ino: session_dir.ino,
        control_dev,
        control_ino,
        width,
        height,
        tablet,
        xwayland,
    };
    let mut line = serde_json::to_vec(&rec)?;
    line.push(b'\n');
    ensure!(
        line.len() <= MAX_READY_LINE_BYTES,
        "lazy readiness record exceeds {MAX_READY_LINE_BYTES}-byte budget"
    );
    Ok(line)
}

pub fn validate_inner_ready_line(
    raw: &[u8],
    session_dir: &OwnedDir,
    control_pin: &PinnedSocket,
    width: u32,
    height: u32,
    tablet: bool,
    xwayland: bool,
) -> Result<Vec<u8>> {
    ensure!(
        !raw.is_empty()
            && raw.len() <= MAX_READY_LINE_BYTES
            && raw.ends_with(b"\n")
            && !raw[..raw.len() - 1].contains(&b'\n'),
        "invalid or oversized inner lazy readiness record"
    );
    let rec: ReadyRecord =
        serde_json::from_slice(&raw[..raw.len() - 1]).context("malformed inner lazy readiness JSON")?;
    let expected = ReadyRecord {
        v: 1,
        dir: session_dir.path.to_str().context("non-UTF-8 session dir")?.to_owned(),
        dir_dev: session_dir.dev,
        dir_ino: session_dir.ino,
        control_dev: control_pin.dev,
        control_ino: control_pin.ino,
        width,
        height,
        tablet,
        xwayland,
    };
    ensure!(rec == expected, "inner lazy readiness record mismatch");
    Ok(raw.to_vec())
}

pub fn write_ready_and_close(ready_fd: OwnedFd, line: &[u8]) -> Result<bool> {
    let mut sent = 0usize;
    while sent < line.len() {
        let rc =
            unsafe { libc::write(ready_fd.as_raw_fd(), line[sent..].as_ptr().cast(), line.len() - sent) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == ErrorKind::BrokenPipe {
                return Ok(false);
            }
            return Err(err.into());
        }
        if rc == 0 {
            return Ok(false);
        }
        sent += rc as usize;
    }
    drop(ready_fd);
    Ok(true)
}

fn current_env_map() -> EnvMap {
    std::env::vars_os().filter(|(k, _)| k != OsStr::new(SCOPE_BOOT_ENV)).collect()
}

pub fn probe_scoped_manager(sys: &SysEnv, stop: &StopControl) -> Result<(PathBuf, PathBuf, bool)> {
    ensure!(
        sys.cgroup_root.join("cgroup.controllers").is_file(),
        "--memory-max requires unified cgroup v2 (/sys/fs/cgroup/cgroup.controllers)"
    );
    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let systemd_run = which_in_path("systemd-run", &path_env)
        .context("--memory-max requires systemd-run and systemctl in PATH")?;
    let systemctl = which_in_path("systemctl", &path_env)
        .context("--memory-max requires systemd-run and systemctl in PATH")?;
    let env = current_env_map();
    let show_argv: Vec<OsString> = vec![
        systemctl.as_os_str().to_owned(),
        "--user".into(),
        "--no-ask-password".into(),
        "show".into(),
        "--property=Version".into(),
    ];
    run_interruptible(&show_argv, &env, None, Duration::from_secs(3), Some(stop)).map_err(|e| {
        if is_aborted(&e) {
            e
        } else {
            anyhow!("user systemd manager unavailable for --memory-max: {e:#}")
        }
    })?;
    let help_argv = vec![systemd_run.as_os_str().to_owned(), "--help".into()];
    let help_raw = run_interruptible(&help_argv, &env, None, Duration::from_secs(2), Some(stop))?;
    let has_expand_no = help_raw.windows(b"--expand-environment".len()).any(|w| w == b"--expand-environment");
    Ok((systemd_run, systemctl, has_expand_no))
}

pub fn can_use_auto_lazy_scope(argv: &[OsString], sys: &SysEnv, stop: &StopControl) -> Result<bool> {
    if !sys.is_real_proc || sys.cgroup_root != Path::new("/sys/fs/cgroup") {
        return Ok(false);
    }
    let Ok(self_rel) = read_unified_cgroup(None, sys) else {
        return Ok(false);
    };
    let uid = sys.eff_uid();
    let user_svc = format!("user.slice/user-{uid}.slice/user@{uid}.service");
    if !self_rel.starts_with(&format!("/{user_svc}/")) {
        return Ok(false);
    }
    let procs_p = sys.cgroup_root.join(&user_svc).join("cgroup.procs");
    let cpath = match std::ffi::CString::new(procs_p.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => return Ok(false),
    };
    if unsafe { libc::access(cpath.as_ptr(), libc::W_OK) } != 0 {
        return Ok(false);
    }
    match probe_scoped_manager(sys, stop) {
        Ok((_, _, has_expand_no)) => Ok(has_expand_no || !argv.iter().any(|a| a.as_bytes().contains(&b'$'))),
        Err(e) if is_aborted(&e) => Err(e),
        Err(_) => Ok(false),
    }
}

fn set_so_passcred(fd: BorrowedFd<'_>) -> Result<()> {
    let one: libc::c_int = 1;
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            (&one as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("setsockopt SO_PASSCRED failed");
    }
    Ok(())
}

pub fn send_seqpacket_interruptible(
    fd: BorrowedFd<'_>,
    payload: &[u8],
    deadline: Instant,
    stop: &StopControl,
    label: &str,
) -> Result<()> {
    set_nonblocking(fd, true)?;
    loop {
        stop.check_live()?;
        let left = deadline.saturating_duration_since(Instant::now());
        ensure!(!left.is_zero(), "timed out sending {label} on scoped relay");
        let rev = poll_with_stop(stop, &[(fd, PollFlags::OUT)], left.min(Duration::from_millis(50)))?;
        stop.check_live()?;
        if rev[0].is_empty() {
            continue;
        }
        let n = unsafe {
            libc::send(
                fd.as_raw_fd(),
                payload.as_ptr().cast(),
                payload.len(),
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                continue;
            }
            if matches!(err.raw_os_error(), Some(libc::EPIPE | libc::ECONNRESET)) {
                if !stop.is_stopping() {
                    stop.record_eof();
                }
                return Err(super::procs::AbortedBySignal.into());
            }
            return Err(err).with_context(|| format!("send {label} failed"));
        }
        ensure!(n as usize == payload.len(), "short SEQPACKET send for {label}");
        return Ok(());
    }
}

fn send_seqpacket_with_fds(
    fd: BorrowedFd<'_>,
    payload: &[u8],
    send_fds: &[RawFd],
    deadline: Instant,
    stop: &StopControl,
) -> Result<()> {
    set_nonblocking(fd, true)?;
    let fds_bytes_len = std::mem::size_of_val(send_fds);
    let cmsg_space = unsafe { libc::CMSG_SPACE(fds_bytes_len as u32) } as usize;
    let mut cmsg_buf = vec![0usize; cmsg_space.div_ceil(std::mem::size_of::<usize>())];

    loop {
        stop.check_live()?;
        let left = deadline.saturating_duration_since(Instant::now());
        ensure!(!left.is_zero(), "timed out sending scoped relay acknowledgement");
        let rev = poll_with_stop(stop, &[(fd, PollFlags::OUT)], left.min(Duration::from_millis(50)))?;
        stop.check_live()?;
        if rev[0].is_empty() {
            continue;
        }
        cmsg_buf.fill(0);
        let mut iov = libc::iovec { iov_base: payload.as_ptr() as *mut libc::c_void, iov_len: payload.len() };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space;

        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            ensure!(!cmsg.is_null(), "CMSG_FIRSTHDR returned null");
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fds_bytes_len as u32) as usize;
            std::ptr::copy_nonoverlapping(
                send_fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                fds_bytes_len,
            );
        }

        let n = unsafe { libc::sendmsg(fd.as_raw_fd(), &msg, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                continue;
            }
            return Err(err).context("sendmsg SCM_RIGHTS failed");
        }
        ensure!(n as usize == payload.len(), "short sendmsg on scoped relay");
        return Ok(());
    }
}

fn recv_seqpacket_with_fds(
    fd: BorrowedFd<'_>,
    deadline: Instant,
    stop: &StopControl,
) -> Result<(Vec<u8>, Vec<OwnedFd>, libc::c_int)> {
    set_nonblocking(fd, true)?;
    let mut payload_buf = vec![0u8; 8192];
    let max_fds_bytes = (std::mem::size_of::<libc::c_int>() * 4) as u32;
    let cmsg_space = unsafe { libc::CMSG_SPACE(max_fds_bytes) } as usize;
    let mut cmsg_buf = vec![0usize; cmsg_space.div_ceil(std::mem::size_of::<usize>())];

    loop {
        stop.check_live()?;
        let left = deadline.saturating_duration_since(Instant::now());
        ensure!(!left.is_zero(), "timed out waiting for outer scoped relay acknowledgement");
        let rev = poll_with_stop(stop, &[(fd, PollFlags::IN)], left.min(Duration::from_millis(50)))?;
        stop.check_live()?;
        if rev[0].is_empty() {
            continue;
        }
        cmsg_buf.fill(0);
        let mut iov = libc::iovec { iov_base: payload_buf.as_mut_ptr().cast(), iov_len: payload_buf.len() };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space;

        let n =
            unsafe { libc::recvmsg(fd.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                continue;
            }
            if err.raw_os_error() == Some(libc::ECONNRESET) {
                return Ok((Vec::new(), Vec::new(), 0));
            }
            return Err(err).context("recvmsg scoped relay ack failed");
        }
        // Wrap ALL received FDs immediately in OwnedFd so error paths never leak descriptors.
        let mut rec_fds: Vec<OwnedFd> = Vec::new();
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data_ptr = libc::CMSG_DATA(cmsg);
                    let hdr_len = libc::CMSG_LEN(0) as usize;
                    if (*cmsg).cmsg_len >= hdr_len {
                        let data_len = (*cmsg).cmsg_len - hdr_len;
                        let count = data_len / std::mem::size_of::<libc::c_int>();
                        for i in 0..count {
                            let mut raw_fd: libc::c_int = -1;
                            std::ptr::copy_nonoverlapping(
                                data_ptr.add(i * std::mem::size_of::<libc::c_int>()),
                                (&mut raw_fd as *mut libc::c_int).cast::<u8>(),
                                std::mem::size_of::<libc::c_int>(),
                            );
                            if raw_fd >= 0 {
                                let owned = OwnedFd::from_raw_fd(raw_fd);
                                let _ = set_cloexec(owned.as_fd(), true);
                                rec_fds.push(owned);
                            }
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
        payload_buf.truncate(n as usize);
        return Ok((payload_buf, rec_fds, msg.msg_flags));
    }
}

fn recv_seqpacket_with_creds(
    fd: BorrowedFd<'_>,
) -> std::io::Result<Option<(Vec<u8>, Option<libc::ucred>, libc::c_int)>> {
    let mut payload_buf = vec![0u8; 4096];
    let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::ucred>() as u32) } as usize;
    let mut cmsg_buf = vec![0usize; cmsg_space.div_ceil(std::mem::size_of::<usize>())];
    let mut iov = libc::iovec { iov_base: payload_buf.as_mut_ptr().cast(), iov_len: payload_buf.len() };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space;

    let n = unsafe { libc::recvmsg(fd.as_raw_fd(), &mut msg, libc::MSG_DONTWAIT) };
    if n < 0 {
        let err = std::io::Error::last_os_error();
        if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
            return Ok(None);
        }
        return Err(err);
    }
    let mut creds: Option<libc::ucred> = None;
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_CREDENTIALS {
                let hdr_len = libc::CMSG_LEN(0) as usize;
                if (*cmsg).cmsg_len >= hdr_len + std::mem::size_of::<libc::ucred>() {
                    let mut u: libc::ucred = std::mem::zeroed();
                    std::ptr::copy_nonoverlapping(
                        libc::CMSG_DATA(cmsg),
                        (&mut u as *mut libc::ucred).cast::<u8>(),
                        std::mem::size_of::<libc::ucred>(),
                    );
                    creds = Some(u);
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    payload_buf.truncate(n as usize);
    Ok(Some((payload_buf, creds, msg.msg_flags)))
}

fn getsockname_unix_path(fd: BorrowedFd<'_>) -> Result<PathBuf> {
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    let rc =
        unsafe { libc::getsockname(fd.as_raw_fd(), (&mut addr as *mut libc::sockaddr_un).cast(), &mut len) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("getsockname failed");
    }
    ensure!(addr.sun_family == libc::AF_UNIX as libc::sa_family_t, "not a Unix socket");
    let path_offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
    ensure!((len as usize) > path_offset, "unnamed Unix socket");
    let raw_len = (len as usize - path_offset).min(addr.sun_path.len());
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(addr.sun_path.as_ptr().cast::<u8>(), raw_len) };
    let nul = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    ensure!(nul > 0, "abstract or unnamed Unix socket");
    Ok(PathBuf::from(OsStr::from_bytes(&bytes[..nul])))
}

pub fn receive_relay_handles(
    relay_fd: BorrowedFd<'_>,
    token: &str,
    unit: &str,
    stop: &StopControl,
) -> Result<BorrowedHandles> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let hello = serde_json::to_vec(&json!({ "type": "hello", "token": token, "unit": unit }))?;
    send_seqpacket_interruptible(relay_fd, &hello, deadline, stop, "scoped relay hello")?;

    let (msg, mut rec_fds, flags) = recv_seqpacket_with_fds(relay_fd, deadline, stop)?;
    if msg.is_empty() {
        if !stop.is_stopping() {
            stop.record_eof();
        }
        return Err(super::procs::AbortedBySignal.into());
    }
    ensure!(
        (flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC)) == 0 && rec_fds.len() == 2,
        "invalid FD transfer in outer scoped relay acknowledgement"
    );
    let preview_sock = rec_fds.pop().unwrap();
    let control_sock = rec_fds.pop().unwrap();

    #[derive(Deserialize)]
    struct Ack {
        #[serde(rename = "type")]
        kind: String,
        dir: String,
        dir_id: [u64; 2],
        #[serde(default)]
        session_created: bool,
        control_id: [u64; 2],
        preview_id: [u64; 2],
        runtime: String,
        runtime_id: [u64; 2],
        home: String,
        home_id: [u64; 2],
    }
    let ack: Ack = serde_json::from_slice(&msg).context("invalid outer scoped relay ack payload")?;
    ensure!(ack.kind == "ack", "invalid outer scoped relay acknowledgement payload");

    let session_dir = open_session_dir(Path::new(&ack.dir), false, false, true)?;
    let runtime_dir = open_session_dir(Path::new(&ack.runtime), false, false, false)?;
    let home_dir = open_session_dir(Path::new(&ack.home), false, false, false)?;
    ensure!(
        [session_dir.dev, session_dir.ino] == ack.dir_id
            && [runtime_dir.dev, runtime_dir.ino] == ack.runtime_id
            && [home_dir.dev, home_dir.ino] == ack.home_id,
        "borrowed directory identity mismatch"
    );
    let uid = current_uid();
    let control_pin = open_pinned_socket(&session_dir, "control.sock")?;
    let preview_pin = open_pinned_socket(&session_dir, "preview.sock")?;
    for (sock, pin, expected_id, label) in [
        (&control_sock, &control_pin, ack.control_id, "control_id"),
        (&preview_sock, &preview_pin, ack.preview_id, "preview_id"),
    ] {
        let st = fstat(sock).map_err(std::io::Error::from)?;
        let sock_name = getsockname_unix_path(sock.as_fd())?;
        ensure!(
            FileType::from_raw_mode(st.st_mode) == FileType::Socket
                && st.st_uid == uid
                && sock_name == pin.path
                && [pin.dev, pin.ino] == expected_id,
            "transferred socket identity mismatch ({label})"
        );
    }
    Ok(BorrowedHandles {
        dirs: BorrowedDirs {
            session_dir,
            runtime_dir,
            home_dir,
            control_pin,
            preview_pin,
            session_created: ack.session_created,
        },
        control_sock,
        preview_sock,
    })
}

/// If outer scope supervisor died abruptly (e.g. SIGKILL) and released its exclusive
/// directory locks, reacquire those locks, revalidate identities, and clean up matching
/// sockets/runtime/home (preserving caller-created session directories), tracking any
/// post-takeover failures through `tracker` while continuing independent cleanup.
pub fn cleanup_borrowed_if_outer_dead(h: &mut BorrowedDirs, tracker: &mut FsCleanupTracker) {
    let mut outer_dead = false;
    if let Some(sfd) = h.session_dir.as_fd() {
        match flock(sfd, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                outer_dead = true;
                h.session_dir.locked = true;
                match h.session_dir.matches_path() {
                    Ok(true) => {
                        tracker.track("control.sock", h.control_pin.unlink_if_same());
                        tracker.track("preview.sock", h.preview_pin.unlink_if_same());
                        if h.session_created {
                            h.session_dir.created = true;
                            tracker.track("session_dir", h.session_dir.remove_empty_if_created());
                        }
                    }
                    Ok(false) => {
                        tracker.track("session_dir", Ok(false));
                    }
                    Err(e) => {
                        tracker.track("session_dir", Err(e));
                    }
                }
            }
            Err(rustix::io::Errno::WOULDBLOCK) => {}
            Err(e) => {
                tracker.track("session_dir_lock", Err(std::io::Error::from(e).into()));
            }
        }
    }
    for (label, aux) in [("runtime_dir", &mut h.runtime_dir), ("home_dir", &mut h.home_dir)] {
        if let Some(afd) = aux.as_fd() {
            let retry_until = outer_dead.then(|| Instant::now() + Duration::from_millis(200));
            let lock_res = loop {
                match flock(afd, FlockOperation::NonBlockingLockExclusive) {
                    Ok(()) => break Ok(()),
                    Err(rustix::io::Errno::WOULDBLOCK)
                        if retry_until.is_some_and(|dl| Instant::now() < dl) =>
                    {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(e) => break Err(e),
                }
            };
            match lock_res {
                Ok(()) => {
                    aux.locked = true;
                    match aux.matches_path() {
                        Ok(true) => tracker.track(label, aux.remove_tree_if_same()),
                        Ok(false) => tracker.track(label, Ok(false)),
                        Err(e) => tracker.track(label, Err(e)),
                    }
                }
                Err(rustix::io::Errno::WOULDBLOCK) => {
                    if outer_dead {
                        // Refuse to delete a locked directory, and surface persistent contention
                        // as a cleanup failure so takeover cannot report success while leaving data.
                        tracker.track(
                            label,
                            Err(anyhow!("{label} lock remained held during outer-death takeover")),
                        );
                    }
                }
                Err(e) => {
                    tracker.track(label, Err(std::io::Error::from(e).into()));
                }
            }
        }
    }
    h.preview_pin.close();
    h.control_pin.close();
    h.home_dir.close();
    h.runtime_dir.close();
    h.session_dir.close();
}

pub fn connect_pinned_seqpacket_relay(relay_path: &Path, expected_id: [u64; 2]) -> Result<OwnedFd> {
    let uid = current_uid();
    let parent = relay_path.parent().context("relay path missing parent")?;
    let name = relay_path.file_name().and_then(OsStr::to_str).context("relay path missing name")?;
    let rt_dir = open_session_dir(parent, false, false, false)?;
    let rpin = open_pinned_socket(&rt_dir, name)?;
    ensure!([rpin.dev, rpin.ino] == expected_id, "scoped relay socket identity mismatch");
    let sock = socket_with(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None)
        .map_err(std::io::Error::from)?;
    let addr = SocketAddrUnix::new(&rpin.path)
        .map_err(|e| anyhow!("invalid relay path {}: {e}", rpin.path.display()))?;
    connect(&sock, &addr).map_err(std::io::Error::from).context("connect to pinned SEQPACKET relay")?;
    let (_, peer_uid, _) = peer_cred(sock.as_fd())?;
    ensure!(peer_uid == uid, "scoped relay peer UID mismatch");
    rpin.require_match("scoped relay socket replaced")?;
    Ok(sock)
}

fn terminate_child_bounded(child: &mut Child, grace: Duration, kill_wait: Duration) -> bool {
    let pid = child.id() as i32;
    for (sig, wait_dur) in [
        (libc::SIGTERM, grace.max(Duration::from_millis(50))),
        (libc::SIGKILL, kill_wait.max(Duration::from_millis(100))),
    ] {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        unsafe {
            libc::kill(pid, sig);
        }
        let end = Instant::now() + wait_dur;
        while Instant::now() < end {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return true;
            }
            thread::sleep(Duration::from_millis(15));
        }
    }
    matches!(child.try_wait(), Ok(Some(_)))
}

pub struct ScopedLaunchParams<'a> {
    pub exe: &'a VerifiedExe,
    pub forwarded_argv: Vec<OsString>,
    pub raw_dir: Option<&'a Path>,
    pub lazy_session: bool,
    pub forward_eof: bool,
    pub width: u32,
    pub height: u32,
    pub tablet: bool,
    pub xwayland: bool,
    pub max_norm: Option<&'a str>,
    pub max_bytes: Option<u64>,
    pub swap_norm: Option<&'a str>,
    pub swap_bytes: Option<u64>,
    pub ready_fd: Option<OwnedFd>,
    pub stop: &'a StopControl,
    pub sys: &'a SysEnv,
    pub shutdown_budget: Duration,
}

fn status_to_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        code
    } else if let Some(sig) = status.signal() {
        128 + sig
    } else {
        1
    }
}

/// Unified outer unscoped supervisor for both lazy and manual scoped launches.
pub fn supervise_scoped_launch(mut p: ScopedLaunchParams<'_>) -> Result<i32> {
    let uid = p.sys.eff_uid();
    if !p.lazy_session {
        let rd = p.raw_dir.context("session directory required")?;
        validate_ancestors(&normalize_no_resolve(rd)?, uid, true, false, false)?;
    }
    if p.stop.is_stopping() {
        return Ok(p.stop.stop_exit_code());
    }
    let (systemd_run, systemctl, has_expand_no) = match probe_scoped_manager(p.sys, p.stop) {
        Ok(v) => v,
        Err(e) if is_aborted(&e) => return Ok(p.stop.stop_exit_code()),
        Err(e) => return Err(e),
    };
    if !has_expand_no
        && (p.forwarded_argv.iter().any(|a| a.as_bytes().contains(&b'$'))
            || p.exe.canonical_path.as_os_str().as_bytes().contains(&b'$'))
    {
        bail!("systemd-run lacks --expand-environment=no and argv contains '$'");
    }
    p.exe.verify_still_matches()?;
    if p.stop.is_stopping() {
        return Ok(p.stop.stop_exit_code());
    }

    let mut session_dir = if p.lazy_session {
        allocate_lazy_session_dir()?
    } else {
        open_session_dir(p.raw_dir.unwrap(), true, true, true)?
    };
    let mut fs_tracker = FsCleanupTracker::new();
    let mut control_sock_opt: Option<OwnedFd> = None;
    let mut control_pin_opt: Option<PinnedSocket> = None;
    let mut preview_sock_opt: Option<OwnedFd> = None;
    let mut preview_pin_opt: Option<PinnedSocket> = None;
    let mut runtime_dir_opt: Option<OwnedDir> = None;
    let mut home_dir_opt: Option<OwnedDir> = None;
    let mut relay_pin_opt: Option<PinnedSocket> = None;

    let mut primary_res: Result<i32> = (|| -> Result<i32> {
        let (cs, cp) = bind_pinned_socket(&session_dir, "control.sock", SocketType::STREAM)?;
        control_sock_opt = Some(cs);
        control_pin_opt = Some(cp);
        let (ps, pp) = bind_pinned_socket(&session_dir, "preview.sock", SocketType::STREAM)?;
        preview_sock_opt = Some(ps);
        preview_pin_opt = Some(pp);
        let (rt, home) = allocate_runtime_and_home()?;
        runtime_dir_opt = Some(rt);
        home_dir_opt = Some(home);

        if p.stop.is_stopping() {
            return Ok(p.stop.stop_exit_code());
        }

        let app_id = new_app_id()?;
        let token = random_hex(8)?;
        let unit = format!("cua-{app_id}.scope");
        let use_stdin = p.lazy_session || p.forward_eof;

        let mut outer_relay: Option<OwnedFd> = None;
        let mut inner_relay: Option<OwnedFd> = None;
        let mut relay_listener: Option<OwnedFd> = None;

        let mut boot = ScopeBoot {
            mode: "relay".into(),
            id: app_id.clone(),
            unit: unit.clone(),
            max_bytes: p.max_bytes,
            swap_bytes: p.swap_bytes,
            token: token.clone(),
            arm_eof: true,
            send_ready: p.lazy_session,
            relay_fd: None,
            relay_path: None,
            relay_id: None,
            expected_exe_dev: p.exe.dev,
            expected_exe_ino: p.exe.ino,
        };

        if use_stdin {
            let (outer, inner) =
                socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None)
                    .map_err(std::io::Error::from)
                    .context("create scoped relay socketpair")?;
            set_so_passcred(outer.as_fd())?;
            set_nonblocking(outer.as_fd(), true)?;
            outer_relay = Some(outer);
            inner_relay = Some(inner);
            boot.relay_fd = Some(0);
        } else {
            let rt_ref = runtime_dir_opt.as_ref().unwrap();
            let (rl, rpin) =
                bind_pinned_socket(rt_ref, &format!(".relay-{token}.sock"), SocketType::SEQPACKET)?;
            set_so_passcred(rl.as_fd())?;
            listen(&rl, 1).map_err(std::io::Error::from).context("listen on path relay")?;
            set_nonblocking(rl.as_fd(), true)?;
            boot.relay_path = Some(rpin.path.to_str().context("non-UTF-8 relay path")?.to_owned());
            boot.relay_id = Some([rpin.dev, rpin.ino]);
            relay_listener = Some(rl);
            relay_pin_opt = Some(rpin);
        }

        let boot_payload = serde_json::to_string(&boot)?;
        let mut cmd = Command::new(&systemd_run);
        cmd.args([
            "--user",
            "--no-ask-password",
            "--quiet",
            "--scope",
            "--collect",
            &format!("--unit={unit}"),
            "--description=kmscua private desktop",
        ]);
        if has_expand_no {
            cmd.arg("--expand-environment=no");
        }
        cmd.args(["-p", "Delegate=yes"]);
        if let Some(m) = p.max_norm {
            cmd.args(["-p", &format!("MemoryMax={m}")]);
        }
        if let Some(s) = p.swap_norm {
            cmd.args(["-p", &format!("MemorySwapMax={s}")]);
        }
        cmd.arg("--")
            .arg(&p.exe.canonical_path)
            .args(["private", "start"])
            .args(&p.forwarded_argv)
            .env(SCOPE_BOOT_ENV, boot_payload);
        if use_stdin {
            cmd.stdin(Stdio::from(inner_relay.take().unwrap()));
            if p.lazy_session {
                let err_dup = rustix::io::fcntl_dupfd_cloexec(std::io::stderr().as_fd(), 0)
                    .map_err(std::io::Error::from)?;
                cmd.stdout(Stdio::from(err_dup));
                cmd.stderr(Stdio::inherit());
            }
        }
        configure_child_pre_exec(&mut cmd, p.stop.saved_child_mask(), false, None);
        let mut child = cmd.spawn().context("spawn systemd-run scope")?;
        // Drop `cmd` immediately so outer does not retain the inner socketpair FD in `cmd.stdin`.
        drop(cmd);

        let mut verified_unit: Option<String> = None;
        let mut verified_cg_dir: Option<PathBuf> = None;
        let mut shutdown_dl: Option<Instant> = None;
        let mut forwarded_sigs: u64 = 0;

        let child_rc = |status: std::process::ExitStatus| -> i32 {
            let rc = status_to_code(status);
            if let Some(sig) = p.stop.first_signal() {
                if rc == 0 || p.lazy_session {
                    128 + sig
                } else {
                    rc
                }
            } else if p.stop.eof_seen() && rc == 0 {
                0
            } else if p.lazy_session && rc == 0 {
                1
            } else {
                rc
            }
        };

        let sync_stop = |budget: Duration,
                         shutdown_dl: &mut Option<Instant>,
                         forwarded_sigs: &mut u64,
                         relay_listener: &mut Option<OwnedFd>,
                         outer_relay: &mut Option<OwnedFd>,
                         child: &mut Child| {
            if p.stop.is_stopping() && shutdown_dl.is_none() {
                *shutdown_dl = Some(Instant::now() + budget);
                *relay_listener = None;
                *outer_relay = None;
            }
            let sc = p.stop.signal_count();
            if sc > *forwarded_sigs {
                *forwarded_sigs = sc;
                if matches!(child.try_wait(), Ok(None)) {
                    let sig = p.stop.first_signal().unwrap_or(libc::SIGTERM);
                    unsafe {
                        libc::kill(child.id() as i32, sig);
                    }
                }
            }
        };

        enum WaitEv {
            Exit(std::process::ExitStatus),
            StopTimeout(i32),
            Accept,
            Relay,
        }

        let wait_event = |phase_dl: Option<Instant>,
                          stop_budget: Duration,
                          timeout_msg: Option<&str>,
                          shutdown_dl: &mut Option<Instant>,
                          forwarded_sigs: &mut u64,
                          relay_listener: &mut Option<OwnedFd>,
                          outer_relay: &mut Option<OwnedFd>,
                          child: &mut Child|
         -> Result<WaitEv> {
            loop {
                sync_stop(stop_budget, shutdown_dl, forwarded_sigs, relay_listener, outer_relay, child);
                if let Some(st) = child.try_wait()? {
                    return Ok(WaitEv::Exit(st));
                }
                if let Some(sdl) = *shutdown_dl {
                    if Instant::now() >= sdl {
                        return Ok(WaitEv::StopTimeout(p.stop.stop_exit_code()));
                    }
                    let wait = sdl
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(50))
                        .max(Duration::from_millis(5));
                    let _ = poll_with_stop(p.stop, &[], wait)?;
                    continue;
                }
                if let Some(pdl) = phase_dl {
                    if Instant::now() >= pdl {
                        bail!("{}", timeout_msg.unwrap_or("scoped phase timed out"));
                    }
                }
                let wait = match phase_dl {
                    Some(pdl) => pdl
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(50))
                        .max(Duration::from_millis(5)),
                    None => Duration::from_millis(50),
                };
                let (watch_is_listener, watch_fd) = if let Some(ref rl) = *relay_listener {
                    (true, Some(rl.as_fd()))
                } else if let Some(ref or) = *outer_relay {
                    (false, Some(or.as_fd()))
                } else {
                    (false, None)
                };
                let ready = if let Some(wfd) = watch_fd {
                    !poll_with_stop(p.stop, &[(wfd, PollFlags::IN)], wait)?[0].is_empty()
                } else {
                    let _ = poll_with_stop(p.stop, &[], wait)?;
                    false
                };
                sync_stop(stop_budget, shutdown_dl, forwarded_sigs, relay_listener, outer_relay, child);
                if shutdown_dl.is_none() && ready {
                    return Ok(if watch_is_listener { WaitEv::Accept } else { WaitEv::Relay });
                }
            }
        };

        enum LoopOutcome {
            Exited(i32),
            StopBudgetExpired(i32),
        }

        let loop_res: Result<LoopOutcome> = (|| -> Result<LoopOutcome> {
            // Phase 1: Accept (if path relay), verify hello + SCM_CREDENTIALS + exe + cgroup limits, transfer sockets.
            let ack_dl = Instant::now() + Duration::from_secs(5);
            loop {
                match wait_event(
                    Some(ack_dl),
                    p.shutdown_budget.min(Duration::from_millis(1500)),
                    Some("timed out waiting for scoped relay handshake"),
                    &mut shutdown_dl,
                    &mut forwarded_sigs,
                    &mut relay_listener,
                    &mut outer_relay,
                    &mut child,
                )? {
                    WaitEv::StopTimeout(rc) => return Ok(LoopOutcome::StopBudgetExpired(rc)),
                    WaitEv::Exit(st) => {
                        if p.stop.is_stopping() || !p.lazy_session {
                            return Ok(LoopOutcome::Exited(child_rc(st)));
                        }
                        bail!("scoped inner launcher exited ({st}) before relay verification");
                    }
                    WaitEv::Accept => {
                        let rl = relay_listener.as_ref().unwrap();
                        let raw = unsafe {
                            libc::accept4(
                                rl.as_raw_fd(),
                                std::ptr::null_mut(),
                                std::ptr::null_mut(),
                                libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                            )
                        };
                        if raw < 0 {
                            let err = std::io::Error::last_os_error();
                            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                                continue;
                            }
                            return Err(err).context("accept path relay");
                        }
                        let conn = unsafe { OwnedFd::from_raw_fd(raw) };
                        set_so_passcred(conn.as_fd())?;
                        outer_relay = Some(conn);
                        relay_listener = None;
                    }
                    WaitEv::Relay => {
                        let or = outer_relay.as_ref().unwrap();
                        let Some((msg, creds, flags)) = recv_seqpacket_with_creds(or.as_fd())? else {
                            continue;
                        };
                        if msg.is_empty() {
                            if p.stop.is_stopping() {
                                return Ok(LoopOutcome::StopBudgetExpired(p.stop.stop_exit_code()));
                            }
                            bail!("scoped relay closed before verification");
                        }
                        ensure!(
                            (flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC)) == 0,
                            "truncated control message on scoped relay"
                        );
                        let cred = creds.context("scoped relay peer credential missing")?;
                        ensure!(cred.uid == uid && cred.pid > 0, "scoped relay peer credential mismatch");
                        let peer_meta = fs::metadata(p.sys.proc_root.join(cred.pid.to_string()))
                            .context("scoped relay peer proc missing")?;
                        ensure!(peer_meta.uid() == uid, "scoped relay peer UID mismatch");
                        let parsed_peer = read_bounded(
                            &p.sys.proc_root.join(cred.pid.to_string()).join("stat"),
                            16384,
                            false,
                        )
                        .ok()
                        .flatten()
                        .and_then(|b| parse_stat(&b));
                        ensure!(
                            parsed_peer.is_some_and(|st| !matches!(st.state, b'Z' | b'X' | b'x')),
                            "scoped relay peer is not a live process"
                        );
                        // Recheck inner binary image matches verified outer executable before FD transfer.
                        if p.sys.is_real_proc {
                            let peer_exe =
                                fs::metadata(p.sys.proc_root.join(cred.pid.to_string()).join("exe"))
                                    .context("inspect scoped relay peer exe")?;
                            ensure!(
                                (peer_exe.dev(), peer_exe.ino()) == (p.exe.dev, p.exe.ino),
                                "scoped relay peer executable image mismatch"
                            );
                        }
                        let hello: Value = serde_json::from_slice(&msg).context("decode scoped hello")?;
                        ensure!(
                            hello.get("type").and_then(Value::as_str) == Some("hello")
                                && hello.get("token").and_then(Value::as_str) == Some(token.as_str())
                                && hello.get("unit").and_then(Value::as_str) == Some(unit.as_str()),
                            "scoped relay handshake payload mismatch"
                        );
                        let (inner_rel, _, _) =
                            verify_scope_limits(&unit, p.max_bytes, p.swap_bytes, Some(cred.pid), p.sys)?;
                        let cp = control_pin_opt.as_ref().unwrap();
                        let pp = preview_pin_opt.as_ref().unwrap();
                        let rt_ref = runtime_dir_opt.as_ref().unwrap();
                        let home_ref = home_dir_opt.as_ref().unwrap();
                        ensure!(
                            session_dir.matches_path()?
                                && cp.matches()
                                && pp.matches()
                                && rt_ref.matches_path()?
                                && home_ref.matches_path()?,
                            "session paths changed before scoped relay transfer"
                        );
                        // Deferred unlink of path relay ONLY after authenticated hello + scope verification!
                        if let Some(ref mut rpin) = relay_pin_opt {
                            fs_tracker.track("relay.sock", rpin.unlink_if_same());
                        }
                        verified_unit = Some(unit.clone());
                        verified_cg_dir = Some(p.sys.cgroup_root.join(inner_rel.trim_start_matches('/')));

                        let ack_body = serde_json::to_vec(&json!({
                            "type": "ack",
                            "dir": session_dir.path.to_str().context("non-UTF-8 session dir")?,
                            "dir_id": [session_dir.dev, session_dir.ino],
                            "session_created": session_dir.created,
                            "control_id": [cp.dev, cp.ino],
                            "preview_id": [pp.dev, pp.ino],
                            "runtime": rt_ref.path.to_str().context("non-UTF-8 runtime dir")?,
                            "runtime_id": [rt_ref.dev, rt_ref.ino],
                            "home": home_ref.path.to_str().context("non-UTF-8 home dir")?,
                            "home_id": [home_ref.dev, home_ref.ino],
                        }))?;
                        let fds = [
                            control_sock_opt.as_ref().unwrap().as_raw_fd(),
                            preview_sock_opt.as_ref().unwrap().as_raw_fd(),
                        ];
                        match send_seqpacket_with_fds(
                            or.as_fd(),
                            &ack_body,
                            &fds,
                            Instant::now() + Duration::from_secs(2),
                            p.stop,
                        ) {
                            Ok(()) => {}
                            Err(e) if is_aborted(&e) => continue,
                            Err(e) => return Err(e),
                        }
                        control_sock_opt = None;
                        preview_sock_opt = None;
                        break;
                    }
                }
            }

            // Phase 2 (lazy only): Receive, validate, and forward single READY line.
            if p.lazy_session {
                let ready_dl = Instant::now() + Duration::from_secs(25);
                let mut pkt_buf = vec![0u8; MAX_READY_LINE_BYTES + 256];
                loop {
                    match wait_event(
                        Some(ready_dl),
                        p.shutdown_budget,
                        Some("timed out waiting for scoped inner desktop readiness"),
                        &mut shutdown_dl,
                        &mut forwarded_sigs,
                        &mut relay_listener,
                        &mut outer_relay,
                        &mut child,
                    )? {
                        WaitEv::StopTimeout(rc) => return Ok(LoopOutcome::StopBudgetExpired(rc)),
                        WaitEv::Exit(st) => {
                            if p.stop.is_stopping() {
                                return Ok(LoopOutcome::Exited(child_rc(st)));
                            }
                            bail!("scoped inner launcher exited ({st}) before readiness");
                        }
                        WaitEv::Accept => continue,
                        WaitEv::Relay => {
                            let or = outer_relay.as_ref().unwrap();
                            let n = unsafe {
                                libc::recv(
                                    or.as_raw_fd(),
                                    pkt_buf.as_mut_ptr().cast(),
                                    pkt_buf.len(),
                                    libc::MSG_DONTWAIT,
                                )
                            };
                            if n < 0 {
                                let err = std::io::Error::last_os_error();
                                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                                    continue;
                                }
                                return Err(err).context("recv scoped readiness failed");
                            }
                            if n == 0 {
                                if p.stop.is_stopping() {
                                    return Ok(LoopOutcome::StopBudgetExpired(p.stop.stop_exit_code()));
                                }
                                bail!("scoped relay closed before readiness");
                            }
                            let validated = validate_inner_ready_line(
                                &pkt_buf[..n as usize],
                                &session_dir,
                                control_pin_opt.as_ref().unwrap(),
                                p.width,
                                p.height,
                                p.tablet,
                                p.xwayland,
                            )?;
                            if let Some(rfd) = p.ready_fd.take() {
                                if !write_ready_and_close(rfd, &validated)? {
                                    p.stop.record_eof();
                                    sync_stop(
                                        p.shutdown_budget,
                                        &mut shutdown_dl,
                                        &mut forwarded_sigs,
                                        &mut relay_listener,
                                        &mut outer_relay,
                                        &mut child,
                                    );
                                }
                            }
                            break;
                        }
                    }
                }
            }

            // Phase 3: Supervise running scoped child until exit, EOF, signal, or relay drop.
            let mut extra_buf = [0u8; 256];
            loop {
                match wait_event(
                    None,
                    p.shutdown_budget,
                    None,
                    &mut shutdown_dl,
                    &mut forwarded_sigs,
                    &mut relay_listener,
                    &mut outer_relay,
                    &mut child,
                )? {
                    WaitEv::StopTimeout(rc) => return Ok(LoopOutcome::StopBudgetExpired(rc)),
                    WaitEv::Exit(st) => return Ok(LoopOutcome::Exited(child_rc(st))),
                    WaitEv::Accept => continue,
                    WaitEv::Relay => {
                        let n = {
                            let or = outer_relay.as_ref().unwrap();
                            unsafe {
                                libc::recv(
                                    or.as_raw_fd(),
                                    extra_buf.as_mut_ptr().cast(),
                                    extra_buf.len(),
                                    libc::MSG_DONTWAIT,
                                )
                            }
                        };
                        if n < 0 {
                            let err = std::io::Error::last_os_error();
                            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                                continue;
                            }
                            outer_relay = None;
                        } else if n == 0 {
                            outer_relay = None;
                            if p.lazy_session && !p.stop.is_stopping() {
                                let settle_end = Instant::now() + Duration::from_millis(250);
                                while matches!(child.try_wait(), Ok(None))
                                    && Instant::now() < settle_end
                                    && !p.stop.is_stopping()
                                {
                                    sync_stop(
                                        p.shutdown_budget,
                                        &mut shutdown_dl,
                                        &mut forwarded_sigs,
                                        &mut relay_listener,
                                        &mut outer_relay,
                                        &mut child,
                                    );
                                    let _ = poll_with_stop(p.stop, &[], Duration::from_millis(20));
                                }
                                if matches!(child.try_wait(), Ok(None)) && !p.stop.is_stopping() {
                                    bail!("scoped inner closed lifetime relay while still running");
                                }
                            }
                        } else {
                            outer_relay = None;
                            bail!("unexpected post-ready message on scoped relay");
                        }
                    }
                }
            }
        })();

        // Teardown scoped child and cgroup scope cleanly, preserving any late child exit
        // status during the grace period and failing loudly if forced termination was needed.
        drop(p.ready_fd.take());
        drop(relay_listener.take());
        drop(outer_relay.take());
        let cleanup_dl = Instant::now() + Duration::from_millis(4500);
        let mut cleanup_ok = true;
        let mut late_exit = child.try_wait().ok().flatten();
        if late_exit.is_none() {
            let wait_s =
                if shutdown_dl.is_some() { Duration::from_millis(800) } else { Duration::from_millis(1500) };
            let end = Instant::now() + wait_s;
            while Instant::now() < end {
                if let Ok(Some(st)) = child.try_wait() {
                    late_exit = Some(st);
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        let mut forced_kill = false;
        if late_exit.is_none() {
            forced_kill = true;
            if let Some(ref cg_dir) = verified_cg_dir {
                let kk = cg_dir.join("cgroup.kill");
                if kk.is_file() {
                    let _ = fs::write(&kk, "1\n");
                }
            }
            if !terminate_child_bounded(&mut child, Duration::from_millis(200), Duration::from_millis(1500)) {
                cleanup_ok = false;
            }
        }
        if !cleanup_verified_scope(
            verified_unit.as_deref(),
            verified_cg_dir.as_deref(),
            &systemctl,
            p.stop.saved_child_mask(),
            cleanup_dl,
        ) {
            cleanup_ok = false;
        }

        match loop_res {
            Ok(outcome) => {
                if !cleanup_ok {
                    bail!("failed to clean up transient scope {}", verified_unit.as_deref().unwrap_or(&unit));
                }
                match outcome {
                    LoopOutcome::Exited(rc) => Ok(rc),
                    LoopOutcome::StopBudgetExpired(stop_code) => {
                        if let Some(st) = late_exit {
                            let rc = child_rc(st);
                            Ok(if rc != 0 { rc } else { stop_code })
                        } else if forced_kill {
                            bail!(
                                "scoped inner host exceeded shutdown budget and required forced termination"
                            );
                        } else {
                            Ok(stop_code)
                        }
                    }
                }
            }
            Err(e) => {
                if !cleanup_ok {
                    diag(&format!(
                        "private desktop: scope cleanup incomplete after failure ({})",
                        verified_unit.as_deref().unwrap_or(&unit)
                    ));
                }
                Err(e)
            }
        }
    })();

    // Always clean up owned filesystem resources in LIFO order.
    drop(control_sock_opt);
    drop(preview_sock_opt);
    if let Some(ref mut rpin) = relay_pin_opt {
        fs_tracker.track("relay.sock", rpin.unlink_if_same());
    }
    if let Some(ref mut home) = home_dir_opt {
        fs_tracker.track("home_dir", home.remove_tree_if_same());
    }
    if let Some(ref mut rt) = runtime_dir_opt {
        fs_tracker.track("runtime_dir", rt.remove_tree_if_same());
    }
    if let Some(ref mut pp) = preview_pin_opt {
        fs_tracker.track("preview.sock", pp.unlink_if_same());
    }
    if let Some(ref mut cp) = control_pin_opt {
        fs_tracker.track("control.sock", cp.unlink_if_same());
    }
    fs_tracker.track("session_dir", session_dir.remove_empty_if_created());

    if let Err(fs_err) = fs_tracker.finish(p.lazy_session, primary_res.is_err()) {
        if primary_res.is_ok() {
            primary_res = Err(fs_err);
        }
    }
    primary_res
}
