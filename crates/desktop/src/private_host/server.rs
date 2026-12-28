use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::net::{connect, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
use serde_json::{json, Value};

use super::paths::{diag, set_nonblocking};
use super::pointer::Pointer;
use super::procs::{
    configure_child_pre_exec, is_aborted, poll_with_stop, stop_managed_groups, ManagedGroup, RegisteredRuns,
    StopControl, SysEnv,
};
use super::sway::{
    capture_png, check_geometry, count_sway_windows, focused_window, parse_chord, query_sway, which_in_path,
    EnvMap,
};
use super::tablet::Tablet;

pub const MAX_PREVIEW_BYTES: usize = 80 << 20;
const MAX_CONTROL_REQUEST_BYTES: usize = 512 * 1024;

pub struct FsCleanupTracker {
    pub false_labels: Vec<String>,
    pub io_errors: Vec<(String, String)>,
}

impl FsCleanupTracker {
    pub fn new() -> Self {
        Self { false_labels: Vec::new(), io_errors: Vec::new() }
    }

    pub fn track(&mut self, label: &str, res: Result<bool>) {
        match res {
            Ok(true) => {}
            Ok(false) => self.false_labels.push(label.to_owned()),
            Err(e) => self.io_errors.push((label.to_owned(), format!("{e:#}"))),
        }
    }

    pub fn finish(&self, strict: bool, primary_failed: bool) -> Result<()> {
        if self.io_errors.is_empty() && self.false_labels.is_empty() {
            return Ok(());
        }
        if primary_failed {
            for (lbl, err) in &self.io_errors {
                diag(&format!("private desktop: cleanup error ({lbl}): {err}"));
            }
            if !self.false_labels.is_empty() {
                diag(&format!("private desktop: cleanup incomplete: {}", self.false_labels.join(", ")));
            }
            return Ok(());
        }
        if let Some((first_lbl, first_err)) = self.io_errors.first() {
            for (lbl, err) in self.io_errors.iter().skip(1) {
                diag(&format!("private desktop: secondary cleanup error ({lbl}): {err}"));
            }
            bail!("cleanup error ({first_lbl}): {first_err}");
        }
        if strict && !self.false_labels.is_empty() {
            bail!("incomplete private desktop filesystem cleanup: {}", self.false_labels.join(", "));
        }
        Ok(())
    }
}

fn wait_fd_ready(
    fd: BorrowedFd<'_>,
    write: bool,
    deadline: Instant,
    stop: Option<&StopControl>,
    label: &str,
) -> Result<()> {
    let flags = if write { PollFlags::OUT } else { PollFlags::IN };
    loop {
        if let Some(sc) = stop {
            sc.check_live()?;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        ensure!(!left.is_zero(), "{label} {} timed out", if write { "write" } else { "read" });
        let ready = if let Some(sc) = stop {
            let slice =
                if write { left.min(Duration::from_millis(50)) } else { left.min(Duration::from_millis(50)) };
            let rev = poll_with_stop(sc, &[(fd, flags)], slice)?;
            sc.check_live()?;
            !rev[0].is_empty()
        } else {
            let ts = Timespec::try_from(left)?;
            let mut pfds = [PollFd::new(&fd, flags)];
            match poll(&mut pfds, Some(&ts)) {
                Ok(0) => bail!("{label} {} timed out", if write { "write" } else { "read" }),
                Ok(_) => !pfds[0].revents().is_empty(),
                Err(rustix::io::Errno::INTR) => false,
                Err(e) => return Err(std::io::Error::from(e).into()),
            }
        };
        if ready {
            return Ok(());
        }
    }
}

pub fn connect_unix_interruptible(
    path: &Path,
    deadline: Instant,
    stop: Option<&StopControl>,
    label: &str,
) -> Result<UnixStream> {
    let addr = SocketAddrUnix::new(path)
        .map_err(|e| anyhow::anyhow!("invalid Unix socket path {}: {e}", path.display()))?;
    loop {
        if let Some(sc) = stop {
            sc.check_live()?;
        }
        ensure!(Instant::now() < deadline, "{label} connect timed out");
        let sock = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )
        .map_err(std::io::Error::from)?;
        match connect(&sock, &addr) {
            Ok(()) => return Ok(UnixStream::from(sock)),
            Err(rustix::io::Errno::INTR) => continue,
            Err(rustix::io::Errno::INPROGRESS) => {
                wait_fd_ready(sock.as_fd(), true, deadline, stop, label)?;
                let mut so_err: libc::c_int = 0;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                let rc = unsafe {
                    libc::getsockopt(
                        sock.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        (&mut so_err as *mut libc::c_int).cast(),
                        &mut len,
                    )
                };
                if rc != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                if so_err != 0 {
                    return Err(std::io::Error::from_raw_os_error(so_err).into());
                }
                return Ok(UnixStream::from(sock));
            }
            Err(rustix::io::Errno::AGAIN) => {
                let rem = deadline.saturating_duration_since(Instant::now());
                ensure!(!rem.is_zero(), "{label} connect timed out");
                let step = rem.min(Duration::from_millis(20));
                if let Some(sc) = stop {
                    sc.wait_interruptible(step)?;
                } else {
                    thread::sleep(step);
                }
                continue;
            }
            Err(e) => {
                return Err(std::io::Error::from(e))
                    .with_context(|| format!("connect to {}", path.display()));
            }
        }
    }
}

pub fn sendall_bounded(
    fd: BorrowedFd<'_>,
    payload: &[u8],
    deadline: Instant,
    stop: Option<&StopControl>,
    label: &str,
) -> Result<()> {
    set_nonblocking(fd, true)?;
    let mut sent = 0usize;
    while sent < payload.len() {
        wait_fd_ready(fd, true, deadline, stop, label)?;
        let n = unsafe {
            libc::send(
                fd.as_raw_fd(),
                payload[sent..].as_ptr().cast(),
                payload.len() - sent,
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                continue;
            }
            return Err(err).with_context(|| format!("{label} write failed"));
        }
        if n == 0 {
            bail!("{label} socket closed during write");
        }
        sent += n as usize;
    }
    Ok(())
}

pub fn recv_exact_bounded(
    fd: BorrowedFd<'_>,
    size: usize,
    deadline: Instant,
    stop: Option<&StopControl>,
    label: &str,
) -> Result<Vec<u8>> {
    set_nonblocking(fd, true)?;
    let mut buf = Vec::with_capacity(size.min(65536));
    let mut chunk = [0u8; 65536];
    while buf.len() < size {
        wait_fd_ready(fd, false, deadline, stop, label)?;
        let want = (size - buf.len()).min(chunk.len());
        let n = unsafe { libc::recv(fd.as_raw_fd(), chunk.as_mut_ptr().cast(), want, libc::MSG_DONTWAIT) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                continue;
            }
            return Err(err).with_context(|| format!("{label} read failed"));
        }
        if n == 0 {
            bail!("{label} closed before full reply");
        }
        buf.extend_from_slice(&chunk[..n as usize]);
    }
    Ok(buf)
}

pub fn recv_until_eof_or_limit(
    fd: BorrowedFd<'_>,
    limit: Option<usize>,
    deadline: Instant,
    stop: Option<&StopControl>,
    stop_on_register_line: bool,
) -> Result<Vec<u8>> {
    set_nonblocking(fd, true)?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 65536];
    while limit.is_none_or(|lim| buf.len() <= lim) {
        wait_fd_ready(fd, false, deadline, stop, "private desktop")?;
        let want = match limit {
            None => chunk.len(),
            Some(lim) => (lim + 1 - buf.len()).min(chunk.len()),
        };
        let n = unsafe { libc::recv(fd.as_raw_fd(), chunk.as_mut_ptr().cast(), want, libc::MSG_DONTWAIT) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                continue;
            }
            return Err(err).context("private desktop read failed");
        }
        if n == 0 {
            return Ok(buf);
        }
        buf.extend_from_slice(&chunk[..n as usize]);
        if stop_on_register_line
            && buf.starts_with(b"[\"register-run\"")
            && buf.ends_with(b"\n")
            && buf.iter().filter(|&&b| b == b'\n').count() == 1
        {
            return Ok(buf);
        }
    }
    bail!("private desktop message exceeded size limit")
}

pub fn readline_bounded(
    fd: BorrowedFd<'_>,
    limit: usize,
    deadline: Instant,
    stop: Option<&StopControl>,
) -> Result<Vec<u8>> {
    set_nonblocking(fd, true)?;
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while buf.len() < limit {
        wait_fd_ready(fd, false, deadline, stop, "private desktop handshake")?;
        let n = unsafe { libc::recv(fd.as_raw_fd(), byte.as_mut_ptr().cast(), 1, libc::MSG_DONTWAIT) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                continue;
            }
            return Err(err).context("private desktop handshake read failed");
        }
        if n == 0 {
            break;
        }
        buf.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    Ok(buf)
}

pub fn run_interruptible(
    argv: &[OsString],
    env: &EnvMap,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
    stop: Option<&StopControl>,
) -> Result<Vec<u8>> {
    ensure!(!argv.is_empty(), "empty command");
    if let Some(sc) = stop {
        sc.check_live()?;
    }
    let deadline = Instant::now() + timeout;
    let prog = match argv[0].to_str() {
        Some(s) if !s.contains('/') => {
            if let Some(p) = env.get(OsStr::new("PATH")).and_then(|pe| which_in_path(s, pe)) {
                p.into_os_string()
            } else {
                argv[0].clone()
            }
        }
        _ => argv[0].clone(),
    };
    let mut cmd = Command::new(&prog);
    cmd.args(&argv[1..])
        .env_clear()
        .envs(env.iter())
        .stdin(if stdin_data.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let saved_mask = stop.and_then(StopControl::saved_child_mask);
    configure_child_pre_exec(&mut cmd, saved_mask, true, None);
    let mut child = cmd.spawn().with_context(|| format!("spawn {}", Path::new(&argv[0]).display()))?;
    let mut group = ManagedGroup::from_pid(child.id() as i32);
    let mut child_in = child.stdin.take();
    let child_out = child.stdout.take().context("missing child stdout")?;
    let child_err = child.stderr.take().context("missing child stderr")?;
    set_nonblocking(child_out.as_fd(), true)?;
    set_nonblocking(child_err.as_fd(), true)?;

    let in_slice = stdin_data.unwrap_or(&[]);
    let mut in_off = 0usize;
    if let Some(ref cin) = child_in {
        if in_slice.is_empty() {
            child_in = None;
        } else {
            set_nonblocking(cin.as_fd(), true)?;
        }
    }

    let mut out_open = true;
    let mut err_open = true;
    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    let mut chunk = [0u8; 65536];

    let run_res: Result<Vec<u8>> = (|| {
        while out_open || err_open || child_in.is_some() {
            if let Some(sc) = stop {
                sc.check_live()?;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "command {:?} timed out", argv[0]);

            let mut watch = Vec::with_capacity(3);
            let out_idx = out_open.then(|| {
                let idx = watch.len();
                watch.push((child_out.as_fd(), PollFlags::IN));
                idx
            });
            let err_idx = err_open.then(|| {
                let idx = watch.len();
                watch.push((child_err.as_fd(), PollFlags::IN));
                idx
            });
            let in_idx = child_in.as_ref().map(|cin| {
                let idx = watch.len();
                watch.push((cin.as_fd(), PollFlags::OUT));
                idx
            });

            let rev = if let Some(sc) = stop {
                poll_with_stop(sc, &watch, left.min(Duration::from_millis(100)))?
            } else {
                let mut pfds: Vec<PollFd<'_>> =
                    watch.iter().map(|&(fd, fl)| PollFd::from_borrowed_fd(fd, fl)).collect();
                let ts = Timespec::try_from(left.min(Duration::from_millis(100)))?;
                match poll(&mut pfds, Some(&ts)) {
                    Ok(_) => {}
                    Err(rustix::io::Errno::INTR) => {}
                    Err(e) => return Err(std::io::Error::from(e).into()),
                }
                pfds.iter().map(|p| p.revents()).collect()
            };

            if let Some(sc) = stop {
                sc.check_live()?;
            }

            if let Some(i_idx) = in_idx {
                if !rev[i_idx].is_empty() {
                    if let Some(ref cin) = child_in {
                        let n = unsafe {
                            libc::write(
                                cin.as_raw_fd(),
                                in_slice[in_off..].as_ptr().cast(),
                                in_slice.len() - in_off,
                            )
                        };
                        if n > 0 {
                            in_off += n as usize;
                            if in_off >= in_slice.len() {
                                child_in = None;
                            }
                        } else if n < 0 {
                            let err = std::io::Error::last_os_error();
                            if err.kind() == ErrorKind::BrokenPipe {
                                child_in = None;
                            } else if !matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                                child_in = None;
                            }
                        }
                    }
                }
            }

            if let Some(o_idx) = out_idx {
                if !rev[o_idx].is_empty() {
                    let n =
                        unsafe { libc::read(child_out.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len()) };
                    if n == 0 {
                        out_open = false;
                    } else if n > 0 {
                        out_buf.extend_from_slice(&chunk[..n as usize]);
                    } else {
                        let err = std::io::Error::last_os_error();
                        if !matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                            out_open = false;
                        }
                    }
                }
            }

            if let Some(e_idx) = err_idx {
                if !rev[e_idx].is_empty() {
                    let n =
                        unsafe { libc::read(child_err.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len()) };
                    if n == 0 {
                        err_open = false;
                    } else if n > 0 {
                        err_buf.extend_from_slice(&chunk[..n as usize]);
                    } else {
                        let err = std::io::Error::last_os_error();
                        if !matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                            err_open = false;
                        }
                    }
                }
            }
        }

        loop {
            if let Some(sc) = stop {
                sc.check_live()?;
            }
            if let Some(rc) = group.reap(Duration::from_millis(50)) {
                if rc != 0 {
                    let stderr_s = String::from_utf8_lossy(&err_buf);
                    bail!("command {:?} failed (exit {rc}): {}", argv[0], stderr_s.trim());
                }
                return Ok(out_buf);
            }
            ensure!(Instant::now() < deadline, "command {:?} timed out waiting to exit", argv[0]);
        }
    })();

    drop(child_in);
    drop(child_out);
    drop(child_err);
    if run_res.is_err() && group.reaped_code.is_none() && !group.lost_ownership {
        stop_managed_groups(
            &mut [&mut group],
            Duration::from_millis(50),
            Instant::now() + Duration::from_millis(500),
        );
    }
    run_res
}

/// Serves read-only cursor-on PNG snapshots on `preview.sock` via in-process `screencopy::capture`.
pub struct PreviewServer {
    stop: StopControl,
    done: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl PreviewServer {
    pub fn start(listener_fd: OwnedFd, wayland_display: PathBuf, width: u32, height: u32) -> Result<Self> {
        set_nonblocking(listener_fd.as_fd(), true)?;
        let listener = UnixListener::from(listener_fd);
        let stop = StopControl::new_uninstalled()?;
        let done = Arc::new(AtomicBool::new(false));
        let w_stop = stop.clone();
        let w_done = done.clone();
        let handle = thread::Builder::new()
            .name("kmscua-preview".into())
            .spawn(move || {
                loop {
                    if w_stop.is_stopping() {
                        break;
                    }
                    let rev = match poll_with_stop(
                        &w_stop,
                        &[(listener.as_fd(), PollFlags::IN)],
                        Duration::from_millis(500),
                    ) {
                        Ok(r) => r,
                        Err(_) => break,
                    };
                    if w_stop.is_stopping() {
                        break;
                    }
                    if rev[0].is_empty() {
                        continue;
                    }
                    let client = match listener.accept() {
                        Ok((c, _)) => c,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
                        Err(_) => break,
                    };
                    let deadline = Instant::now() + Duration::from_secs(5);
                    if let Ok(png) = capture_png(
                        &wayland_display,
                        width,
                        height,
                        true,
                        MAX_PREVIEW_BYTES,
                        deadline,
                        Some(&w_stop),
                    ) {
                        let _ = sendall_bounded(client.as_fd(), &png, deadline, Some(&w_stop), "preview");
                    }
                    let _ = client.shutdown(std::net::Shutdown::Both);
                }
                w_done.store(true, Ordering::Release);
            })
            .context("spawn preview server thread")?;
        Ok(Self { stop, done, handle: Some(handle) })
    }

    pub fn stop(&mut self, deadline: Instant) -> bool {
        self.stop.record_eof();
        while !self.done.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if !self.done.load(Ordering::Acquire) {
            return false;
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        true
    }
}

pub struct ServeParams<'a> {
    pub listener_fd: OwnedFd,
    pub env: &'a EnvMap,
    pub wayland_display: &'a Path,
    pub swaysock: &'a Path,
    pub sway: &'a mut ManagedGroup,
    pub bus: &'a mut ManagedGroup,
    pub owner: &'a mut Option<ManagedGroup>,
    pub width: u32,
    pub height: u32,
    pub tablet: Option<&'a Tablet>,
    pub pointer: &'a Pointer,
    pub app_env_payload: &'a [u8],
    pub stop: &'a StopControl,
    pub app_id: &'a str,
    pub lazy_session: bool,
    pub memory_capped: bool,
    pub registered_runs: Option<&'a mut RegisteredRuns>,
    pub scope_unit: Option<&'a str>,
    pub sys: &'a SysEnv,
}

fn parse_i32_arg(s: &str, name: &str) -> Result<i32> {
    s.parse::<i32>().with_context(|| format!("invalid integer for {name}: {s:?}"))
}

fn dispatch_request(args: &[String], client: &UnixStream, p: &mut ServeParams<'_>) -> Result<Vec<u8>> {
    p.stop.check_live()?;
    if args == ["windows"] {
        let dl = Instant::now() + Duration::from_millis(120);
        check_geometry(p.swaysock, p.width, p.height, dl, p.stop)?;
        let tree = query_sway(p.swaysock, 4, &[], dl, p.stop)?;
        let count = count_sway_windows(&tree)?;
        let mut out = serde_json::to_vec(&json!({ "count": count }))?;
        out.push(b'\n');
        return Ok(out);
    }
    if args.first().map(String::as_str) == Some("register-run") {
        ensure!(
            p.lazy_session
                && p.registered_runs.is_some()
                && args.len() == 2
                && !p.app_id.is_empty()
                && args[1] == p.app_id,
            "invalid private desktop command or arguments"
        );
        let regs = p.registered_runs.as_mut().unwrap();
        regs.register(client, p.scope_unit, p.stop, p.sys)?;
        return Ok(b"OK\n".to_vec());
    }

    let dl = Instant::now() + Duration::from_secs(2);
    check_geometry(p.swaysock, p.width, p.height, dl, p.stop)?;

    let effective_args: &[String] = if args.first().map(String::as_str) == Some("guard") {
        ensure!(
            args.len() >= 3
                && matches!(args[2].as_str(), "click" | "move" | "drag" | "scroll" | "key" | "type" | "pen"),
            "guard requires a window id and an input command"
        );
        let tree = query_sway(p.swaysock, 4, &[], dl, p.stop)?;
        let cur = focused_window(&tree);
        let id_match = cur
            .as_ref()
            .and_then(|v| v.get("id"))
            .and_then(Value::as_i64)
            .is_some_and(|id| id.to_string() == args[1]);
        ensure!(id_match, "focus changed; input refused");
        &args[2..]
    } else {
        args
    };

    p.stop.check_live()?;
    let strs: Vec<&str> = effective_args.iter().map(String::as_str).collect();
    match strs.as_slice() {
        ["info"] => {
            let mut map = serde_json::Map::new();
            map.insert("backend".into(), Value::String("sway".into()));
            map.insert("width".into(), Value::from(p.width));
            map.insert("height".into(), Value::from(p.height));
            if p.tablet.is_some() {
                map.insert("tablet".into(), Value::Bool(true));
            }
            if p.lazy_session {
                map.insert("register_run".into(), Value::Bool(true));
                map.insert("memory_capped".into(), Value::Bool(p.memory_capped));
            }
            let mut out = serde_json::to_vec(&Value::Object(map))?;
            out.push(b'\n');
            Ok(out)
        }
        ["app-env"] => Ok(p.app_env_payload.to_vec()),
        ["focus"] => {
            let tree = query_sway(p.swaysock, 4, &[], dl, p.stop)?;
            let mut out = serde_json::to_vec(&focused_window(&tree).unwrap_or_else(|| json!({})))?;
            out.push(b'\n');
            Ok(out)
        }
        ["screencopy"] => Ok(p.wayland_display.as_os_str().as_bytes().to_vec()),
        ["frame"] => capture_png(
            p.wayland_display,
            p.width,
            p.height,
            false,
            MAX_PREVIEW_BYTES,
            Instant::now() + Duration::from_secs(5),
            Some(p.stop),
        ),
        ["move", x, y] => {
            p.pointer.move_to(parse_i32_arg(x, "x")?, parse_i32_arg(y, "y")?)?;
            Ok(b"OK\n".to_vec())
        }
        ["click", x, y] => {
            p.pointer.click(parse_i32_arg(x, "x")?, parse_i32_arg(y, "y")?, "left", 1)?;
            Ok(b"OK\n".to_vec())
        }
        ["click", x, y, button] => {
            p.pointer.click(parse_i32_arg(x, "x")?, parse_i32_arg(y, "y")?, button, 1)?;
            Ok(b"OK\n".to_vec())
        }
        ["click", x, y, button, count] => {
            let cnt: u32 = count.parse().context("invalid click count")?;
            p.pointer.click(parse_i32_arg(x, "x")?, parse_i32_arg(y, "y")?, button, cnt)?;
            Ok(b"OK\n".to_vec())
        }
        ["drag", x, y, a, b] => {
            p.pointer.drag(
                parse_i32_arg(x, "x")?,
                parse_i32_arg(y, "y")?,
                parse_i32_arg(a, "end_x")?,
                parse_i32_arg(b, "end_y")?,
                "left",
            )?;
            Ok(b"OK\n".to_vec())
        }
        ["drag", x, y, a, b, button] => {
            p.pointer.drag(
                parse_i32_arg(x, "x")?,
                parse_i32_arg(y, "y")?,
                parse_i32_arg(a, "end_x")?,
                parse_i32_arg(b, "end_y")?,
                button,
            )?;
            Ok(b"OK\n".to_vec())
        }
        ["scroll", x, y, dx, dy] => {
            p.pointer.scroll(
                parse_i32_arg(x, "x")?,
                parse_i32_arg(y, "y")?,
                parse_i32_arg(dx, "dx")?,
                parse_i32_arg(dy, "dy")?,
            )?;
            Ok(b"OK\n".to_vec())
        }
        ["pen", body] => {
            let tab = p.tablet.context("private desktop requires --tablet for stylus input")?;
            tab.stroke(body, client.as_fd(), p.stop)?;
            Ok(b"OK\n".to_vec())
        }
        ["key", key] => {
            let is_x11 = if p.env.contains_key(OsStr::new("DISPLAY")) {
                let tree = query_sway(p.swaysock, 4, &[], dl, p.stop)?;
                focused_window(&tree)
                    .and_then(|v| v.get("shell").and_then(Value::as_str).map(str::to_owned))
                    .as_deref()
                    == Some("xwayland")
            } else {
                false
            };
            p.stop.check_live()?;
            let mut argv = Vec::new();
            if is_x11 {
                argv.push(OsString::from("xdotool"));
                argv.push(OsString::from("key"));
                for a in parse_chord(key, true)? {
                    argv.push(OsString::from(a));
                }
            } else {
                argv.push(OsString::from("wtype"));
                argv.push(OsString::from("-s"));
                argv.push(OsString::from("40"));
                for a in parse_chord(key, false)? {
                    argv.push(OsString::from(a));
                }
            }
            let _ = run_interruptible(&argv, p.env, None, Duration::from_secs(5), Some(p.stop))?;
            Ok(b"OK\n".to_vec())
        }
        ["type", text] if text.chars().count() <= 65536 && !text.contains('\0') => {
            let is_x11 = if p.env.contains_key(OsStr::new("DISPLAY")) {
                let tree = query_sway(p.swaysock, 4, &[], dl, p.stop)?;
                focused_window(&tree)
                    .and_then(|v| v.get("shell").and_then(Value::as_str).map(str::to_owned))
                    .as_deref()
                    == Some("xwayland")
            } else {
                false
            };
            p.stop.check_live()?;
            let argv: Vec<OsString> = if is_x11 {
                let delay = if text.is_ascii() || text.chars().count() > 100 { "1" } else { "15" };
                ["xdotool", "type", "--delay", delay, "--file", "-"].iter().map(OsString::from).collect()
            } else {
                ["wtype", "-s", "40", "-"].iter().map(OsString::from).collect()
            };
            let _ =
                run_interruptible(&argv, p.env, Some(text.as_bytes()), Duration::from_secs(5), Some(p.stop))?;
            Ok(b"OK\n".to_vec())
        }
        _ => bail!("invalid private desktop command or arguments"),
    }
}

pub fn serve(mut p: ServeParams<'_>) -> Result<i32> {
    set_nonblocking(p.listener_fd.as_fd(), true)?;

    loop {
        if p.stop.is_stopping() {
            return Ok(p.stop.stop_exit_code());
        }
        if let Some(ref mut owner) = p.owner {
            if let Some(rc) = owner.exited_status() {
                return Ok(rc);
            }
        }
        if p.sway.exited_status().is_some() || p.bus.exited_status().is_some() {
            bail!("private compositor or session bus exited");
        }
        let rev =
            poll_with_stop(p.stop, &[(p.listener_fd.as_fd(), PollFlags::IN)], Duration::from_millis(50))?;
        if p.stop.is_stopping() {
            return Ok(p.stop.stop_exit_code());
        }
        if rev[0].is_empty() {
            continue;
        }
        let client_raw = unsafe {
            libc::accept4(
                p.listener_fd.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            )
        };
        if client_raw < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
                continue;
            }
            if p.stop.is_stopping() {
                return Ok(p.stop.stop_exit_code());
            }
            return Err(err).context("accept control client");
        }
        let client = UnixStream::from(unsafe { OwnedFd::from_raw_fd(client_raw) });
        let req_res: Result<Vec<u8>> = (|| {
            let body = recv_until_eof_or_limit(
                client.as_fd(),
                Some(MAX_CONTROL_REQUEST_BYTES),
                Instant::now() + Duration::from_secs(3),
                Some(p.stop),
                true,
            )?;
            let args: Vec<String> =
                serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("expected command arguments"))?;
            dispatch_request(&args, &client, &mut p)
        })();
        let reply = match req_res {
            Ok(payload) => {
                let mut out = Vec::with_capacity(1 + payload.len());
                out.push(b'+');
                out.extend_from_slice(&payload);
                out
            }
            Err(e) if is_aborted(&e) || p.stop.is_stopping() => {
                return Ok(p.stop.stop_exit_code());
            }
            Err(e) => {
                let mut out = Vec::new();
                out.push(b'-');
                out.extend_from_slice(format!("{e:#}").as_bytes());
                out
            }
        };
        if let Err(e) = sendall_bounded(
            client.as_fd(),
            &reply,
            Instant::now() + Duration::from_secs(3),
            Some(p.stop),
            "control reply",
        ) {
            if is_aborted(&e) || p.stop.is_stopping() {
                return Ok(p.stop.stop_exit_code());
            }
        }
    }
}
