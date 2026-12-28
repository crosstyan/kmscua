use std::collections::VecDeque;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use kmscua_desktop::private_desktop::{
    is_echild_os_error, poll_fd_readable, read_bounded_ready_line, set_fd_nonblocking, EmptyReadinessEof,
    ExpectedPrivateSession, PrivateDesktop,
};
use kmscua_desktop::private_host::{
    paths::{build_controlled_path, current_uid, validate_tablet_so, validated_xdg_runtime_dir, VerifiedExe},
    ReadyRecord,
};

use super::LazyPrivateConfig;

pub(crate) const MAX_READY_BYTES: usize = 4096;
pub(crate) const MAX_STDERR_TAIL_BYTES: usize = 8192;
pub(crate) const POLL_SLICE: Duration = Duration::from_millis(25);

struct LaunchEnv {
    exe_str: String,
    exe_canonical: PathBuf,
    controlled_path: String,
    xdg_runtime_dir: Option<String>,
    tablet_so_override: Option<String>,
}

fn resolve_self_launch_env(
    cfg: &LazyPrivateConfig,
    check_live: &dyn Fn() -> Result<()>,
) -> Result<LaunchEnv> {
    check_live()?;
    let uid = current_uid();
    let exe = VerifiedExe::verify_current()?;
    check_live()?;
    let env_path = std::env::var_os("PATH");
    let controlled_path = build_controlled_path(uid, env_path.as_deref())?;
    let xdg_runtime_dir = validated_xdg_runtime_dir(uid);
    let tablet_so_override = if cfg.tablet {
        if let Some(raw_ov) = std::env::var_os("KMSCUA_TABLET_SO") {
            let ov_s = raw_ov.to_str().context("KMSCUA_TABLET_SO is not valid UTF-8")?;
            ensure!(!ov_s.is_empty() && !ov_s.chars().any(char::is_control), "invalid KMSCUA_TABLET_SO");
            let p = Path::new(ov_s);
            ensure!(p.is_absolute(), "KMSCUA_TABLET_SO must be an absolute path: {ov_s}");
            let validated = validate_tablet_so(p, uid).context("invalid KMSCUA_TABLET_SO override")?;
            Some(validated.to_str().context("KMSCUA_TABLET_SO is not valid UTF-8")?.to_owned())
        } else {
            None
        }
    } else {
        None
    };
    check_live()?;
    #[cfg(test)]
    let exe_str = cfg.exe_display_override.clone().unwrap_or(exe.canonical_str);
    #[cfg(not(test))]
    let exe_str = exe.canonical_str;
    Ok(LaunchEnv {
        exe_str,
        exe_canonical: exe.canonical_path,
        controlled_path,
        xdg_runtime_dir,
        tablet_so_override,
    })
}

pub(crate) struct StderrRing {
    pub(crate) buf: VecDeque<u8>,
    pub(crate) closed: bool,
}

pub(crate) struct StderrCollector {
    ring: Arc<Mutex<StderrRing>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StderrCollector {
    pub(crate) fn empty() -> Self {
        Self {
            ring: Arc::new(Mutex::new(StderrRing { buf: VecDeque::new(), closed: true })),
            stop: Arc::new(AtomicBool::new(true)),
            handle: None,
        }
    }

    fn spawn(mut pipe: ChildStderr) -> std::io::Result<Self> {
        set_fd_nonblocking(pipe.as_fd())?;
        let ring = Arc::new(Mutex::new(StderrRing { buf: VecDeque::with_capacity(1024), closed: false }));
        let stop = Arc::new(AtomicBool::new(false));
        let (r_bg, s_bg) = (ring.clone(), stop.clone());
        let handle = thread::Builder::new().name("kmscua-lazy-err".into()).spawn(move || {
            let mut chunk = [0u8; 4096];
            let push = |data: &[u8]| {
                let mut g = r_bg.lock().unwrap();
                for &b in data {
                    if g.buf.len() >= MAX_STDERR_TAIL_BYTES {
                        g.buf.pop_front();
                    }
                    g.buf.push_back(b);
                }
            };
            loop {
                if s_bg.load(Ordering::Acquire) {
                    let mut drained = 0usize;
                    let until = Instant::now() + Duration::from_millis(45);
                    while drained < 64 * 1024 && Instant::now() < until {
                        match pipe.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                drained += n;
                                push(&chunk[..n]);
                            }
                        }
                    }
                    break;
                }
                if !matches!(poll_fd_readable(pipe.as_fd(), POLL_SLICE), Ok(true)) {
                    continue;
                }
                let mut slice = 0usize;
                while slice < MAX_STDERR_TAIL_BYTES && !s_bg.load(Ordering::Acquire) {
                    match pipe.read(&mut chunk) {
                        Ok(0) => {
                            r_bg.lock().unwrap().closed = true;
                            return;
                        }
                        Ok(n) => {
                            slice += n;
                            push(&chunk[..n]);
                        }
                        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => break,
                        Err(_) => {
                            r_bg.lock().unwrap().closed = true;
                            return;
                        }
                    }
                }
            }
            r_bg.lock().unwrap().closed = true;
        })?;
        Ok(Self { ring, stop, handle: Some(handle) })
    }

    pub(crate) fn format_tail(&self) -> String {
        format_stderr_ring(&self.ring)
    }

    pub(crate) fn drain_bounded(&mut self, max_wait: Duration) {
        self.stop.store(true, Ordering::Release);
        let until = Instant::now() + max_wait;
        while Instant::now() < until && !self.ring.lock().unwrap().closed {
            thread::sleep(Duration::from_millis(5));
        }
        self.stop_now();
    }

    pub(crate) fn stop_now(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for StderrCollector {
    fn drop(&mut self) {
        self.stop_now();
    }
}

pub(crate) fn format_stderr_ring(ring: &Arc<Mutex<StderrRing>>) -> String {
    let bytes: Vec<u8> = ring.lock().unwrap().buf.iter().copied().collect();
    if bytes.is_empty() {
        return String::new();
    }
    let lossy = String::from_utf8_lossy(&bytes);
    let parts: Vec<&str> = lossy.split(['\r', '\n']).map(str::trim).filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return String::new();
    }
    let mut joined = parts.join(" | ");
    if joined.len() > MAX_STDERR_TAIL_BYTES {
        let mut start = joined.len() - MAX_STDERR_TAIL_BYTES;
        while start < joined.len() && !joined.is_char_boundary(start) {
            start += 1;
        }
        joined.drain(..start);
    }
    format!(" ({joined})")
}

pub(crate) fn try_wait_retrying(child: &mut Child) -> std::io::Result<Option<ExitStatus>> {
    for _ in 0..16 {
        match child.try_wait() {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
    child.try_wait()
}

fn spawn_cooperative_reaper(mut child: Child) {
    let _ = thread::Builder::new().name("kmscua-lazy-reap".into()).spawn(move || loop {
        match child.wait() {
            Ok(_) => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if is_echild_os_error(&e) => break,
            Err(_) => {
                thread::sleep(POLL_SLICE);
                if matches!(try_wait_retrying(&mut child), Ok(Some(_))) {
                    break;
                }
            }
        }
    });
}

pub(crate) struct CleanupOutcome {
    pub(crate) head: Option<String>,
    pub(crate) stderr_tail: String,
}

pub(crate) struct ChildSession {
    child: Option<Child>,
    stdin_writer: Option<ChildStdin>,
    pub(crate) stderr: StderrCollector,
    shutdown_budget: Duration,
}

impl ChildSession {
    fn spawn(env: &LaunchEnv, cfg: &LazyPrivateConfig) -> Result<(Self, UnixStream)> {
        let (ready_parent, ready_child) =
            UnixStream::pair().context("create private readiness socketpair")?;

        #[cfg(test)]
        let mut cmd = if let Some(ref ov) = cfg.launcher_override {
            ensure!(!ov.is_empty(), "empty test launcher override");
            let mut c = Command::new(&ov[0]);
            c.args(&ov[1..]);
            c
        } else {
            let mut c = Command::new("/proc/self/exe");
            c.arg0(&env.exe_canonical).args(["private", "start"]);
            c
        };
        #[cfg(not(test))]
        let mut cmd = {
            let mut c = Command::new("/proc/self/exe");
            c.arg0(&env.exe_canonical).args(["private", "start"]);
            c
        };

        cmd.args(["--lazy-session", "--exit-on-stdin-eof", "--size", &cfg.size]);
        if cfg.xwayland {
            cmd.arg("--xwayland");
        }
        if cfg.tablet {
            cmd.arg("--tablet");
        }
        if let Some(ref m) = cfg.memory_max {
            cmd.args(["--memory-max", m]);
        }
        if let Some(ref s) = cfg.memory_swap_max {
            cmd.args(["--memory-swap-max", s]);
        }
        cmd.env_clear().env("PATH", &env.controlled_path);
        for key in ["USER", "LOGNAME", "LANG", "LC_ALL", "TZ", "DBUS_SESSION_BUS_ADDRESS"] {
            if let Some(val) = std::env::var_os(key).and_then(|v| v.into_string().ok()) {
                if !val.is_empty() && !val.chars().any(char::is_control) {
                    cmd.env(key, val);
                }
            }
        }
        if let Some(ref xdg) = env.xdg_runtime_dir {
            cmd.env("XDG_RUNTIME_DIR", xdg);
        }
        if let Some(ref tablet_so) = env.tablet_so_override {
            cmd.env("KMSCUA_TABLET_SO", tablet_so);
        }
        cmd.current_dir("/")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(OwnedFd::from(ready_child)))
            .stderr(Stdio::piped());

        let res = cmd.spawn().with_context(|| format!("spawn {}", env.exe_canonical.display()));
        drop(cmd);
        let mut child = res?;
        let stdin_writer = child.stdin.take();
        let err_pipe = child.stderr.take();
        let mut sess = Self {
            child: Some(child),
            stdin_writer,
            stderr: StderrCollector::empty(),
            shutdown_budget: cfg.shutdown_budget,
        };
        if let Some(pipe) = err_pipe {
            sess.stderr = match StderrCollector::spawn(pipe) {
                Ok(c) => c,
                Err(e) => {
                    let _ = sess.shutdown_cooperative("failed lazy desktop cleanup");
                    bail!("spawn stderr collector thread failed: {e}");
                }
            };
        }
        Ok((sess, ready_parent))
    }

    pub(crate) fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.as_mut().map(try_wait_retrying).transpose().map(Option::flatten)
    }

    pub(crate) fn mark_reaped(&mut self) {
        self.child = None;
        self.stdin_writer = None;
    }

    pub(crate) fn shutdown_cooperative(&mut self, label: &str) -> CleanupOutcome {
        drop(self.stdin_writer.take());
        let Some(mut child) = self.child.take() else {
            self.stderr.stop_now();
            return CleanupOutcome { head: None, stderr_tail: self.stderr.format_tail() };
        };
        let deadline = Instant::now() + self.shutdown_budget;
        loop {
            match try_wait_retrying(&mut child) {
                Ok(Some(status)) => {
                    self.stderr.drain_bounded(
                        deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(60)),
                    );
                    let head = (!status.success()).then(|| format!("{label} exited with {status}"));
                    return CleanupOutcome { head, stderr_tail: self.stderr.format_tail() };
                }
                Ok(None) if Instant::now() >= deadline => {
                    let pid = child.id();
                    let tail = self.stderr.format_tail();
                    self.stderr.stop_now();
                    spawn_cooperative_reaper(child);
                    let head = format!(
                        "private desktop supervisor (pid {pid}) exceeded {:.1}s cooperative shutdown budget",
                        self.shutdown_budget.as_secs_f32()
                    );
                    return CleanupOutcome { head: Some(head), stderr_tail: tail };
                }
                Ok(None) => thread::sleep(deadline.saturating_duration_since(Instant::now()).min(POLL_SLICE)),
                Err(e) => {
                    let tail = self.stderr.format_tail();
                    self.stderr.stop_now();
                    let head = if is_echild_os_error(&e) {
                        format!("{label}: lost wait ownership of private desktop supervisor (ECHILD)")
                    } else {
                        spawn_cooperative_reaper(child);
                        format!("{label}: wait for private desktop supervisor failed: {e}")
                    };
                    return CleanupOutcome { head: Some(head), stderr_tail: tail };
                }
            }
        }
    }
}

impl Drop for ChildSession {
    fn drop(&mut self) {
        drop(self.stdin_writer.take());
        self.stderr.stop_now();
        let Some(mut child) = self.child.take() else {
            return;
        };
        let deadline = Instant::now() + self.shutdown_budget.min(Duration::from_millis(250));
        while Instant::now() < deadline {
            match try_wait_retrying(&mut child) {
                Ok(Some(_)) => return,
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(e) if is_echild_os_error(&e) => return,
                Err(_) => break,
            }
        }
        spawn_cooperative_reaper(child);
    }
}

pub(crate) struct LaunchedDesktop {
    pub(crate) dir: PathBuf,
    pub(crate) dir_str: String,
    pub(crate) exe_str: String,
    pub(crate) desktop: Arc<PrivateDesktop>,
    pub(crate) child: ChildSession,
}

pub(crate) enum LaunchOutcome {
    Ready(LaunchedDesktop),
    CancelledClean,
    Failed { dir: Option<PathBuf>, error: String, cleanup_error: Option<String> },
}

fn parse_ready_record(raw: &[u8], cfg: &LazyPrivateConfig) -> Result<(PathBuf, ReadyRecord)> {
    let rec: ReadyRecord = serde_json::from_slice(raw).context("decode private desktop readiness JSON")?;
    ensure!(rec.v == 1, "unsupported private desktop readiness version {}", rec.v);
    ensure!(
        !rec.dir.is_empty() && !rec.dir.chars().any(char::is_control),
        "invalid session directory in readiness record"
    );
    let dir_path = PathBuf::from(&rec.dir);
    ensure!(dir_path.is_absolute(), "readiness session directory must be absolute");
    ensure!(
        rec.width == cfg.width
            && rec.height == cfg.height
            && rec.tablet == cfg.tablet
            && rec.xwayland == cfg.xwayland,
        "private desktop readiness record did not match requested options"
    );
    Ok((dir_path, rec))
}

pub(crate) fn launch_and_open(
    cfg: &LazyPrivateConfig,
    cancel: &AtomicBool,
    closing: &AtomicBool,
    deadline: Instant,
) -> LaunchOutcome {
    let is_stopped = || cancel.load(Ordering::Acquire) || closing.load(Ordering::Acquire);
    let check_live = || -> Result<()> {
        if is_stopped() {
            return Err(kmscua::RequestCancelled.into());
        }
        ensure!(Instant::now() < deadline, "timed out starting lazy private desktop");
        Ok(())
    };

    let env = match resolve_self_launch_env(cfg, &check_live).and_then(|e| check_live().map(|()| e)) {
        Ok(e) => e,
        Err(e) if e.downcast_ref::<kmscua::RequestCancelled>().is_some() && is_stopped() => {
            return LaunchOutcome::CancelledClean;
        }
        Err(e) => return LaunchOutcome::Failed { dir: None, error: format!("{e:#}"), cleanup_error: None },
    };

    let (mut child, mut ready_parent) = match ChildSession::spawn(&env, cfg) {
        Ok(pair) => pair,
        Err(e) => return LaunchOutcome::Failed { dir: None, error: format!("{e:#}"), cleanup_error: None },
    };

    let cancelled_at_check = AtomicBool::new(false);
    let exited_before_cleanup = AtomicBool::new(false);
    let raw_ready = {
        let child_cell = Mutex::new(&mut child);
        read_bounded_ready_line(&mut ready_parent, MAX_READY_BYTES, deadline, &|| {
            if is_stopped() {
                cancelled_at_check.store(true, Ordering::Release);
                return Err(kmscua::RequestCancelled.into());
            }
            if let Some(st) =
                child_cell.lock().unwrap().try_wait().context("poll private desktop launcher")?
            {
                exited_before_cleanup.store(true, Ordering::Release);
                bail!("private desktop launcher exited ({st}) before readiness");
            }
            Ok(())
        })
    };
    let zero_byte_eof =
        raw_ready.as_ref().err().is_some_and(|e| e.downcast_ref::<EmptyReadinessEof>().is_some());
    drop(ready_parent);

    if zero_byte_eof && !exited_before_cleanup.load(Ordering::Acquire) {
        let settle = Instant::now() + Duration::from_millis(80);
        while Instant::now() < settle {
            if matches!(child.try_wait(), Ok(Some(_))) {
                exited_before_cleanup.store(true, Ordering::Release);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    let mut announced_dir = None;
    let open_res: Result<(PathBuf, String, PrivateDesktop)> = (|| {
        let (dir_path, rec) = parse_ready_record(&raw_ready?, cfg)?;
        announced_dir = Some(dir_path.clone());
        let expected = ExpectedPrivateSession {
            dir_id: (rec.dir_dev, rec.dir_ino),
            control_id: (rec.control_dev, rec.control_ino),
            width: cfg.width,
            height: cfg.height,
            tablet: cfg.tablet,
        };
        let open_stop = || {
            let stop = is_stopped();
            if stop {
                cancelled_at_check.store(true, Ordering::Release);
            }
            stop
        };
        if open_stop() {
            return Err(kmscua::RequestCancelled.into());
        }
        if let Some(st) = child.try_wait().context("poll private desktop launcher")? {
            exited_before_cleanup.store(true, Ordering::Release);
            bail!("private desktop launcher exited ({st}) during attach");
        }
        let desktop = PrivateDesktop::open_expected_until(&dir_path, Some(expected), deadline, &open_stop)?;
        if open_stop() {
            return Err(kmscua::RequestCancelled.into());
        }
        if let Some(st) = child.try_wait().context("poll private desktop launcher")? {
            exited_before_cleanup.store(true, Ordering::Release);
            bail!("private desktop launcher exited ({st}) before commit");
        }
        desktop.verify_live_pin().context("private desktop pin invalid before commit")?;
        ensure!(Instant::now() < deadline, "timed out before committing private desktop session");
        Ok((dir_path, rec.dir, desktop))
    })();

    match open_res {
        Ok((dir, dir_str, desktop)) => LaunchOutcome::Ready(LaunchedDesktop {
            dir,
            dir_str,
            exe_str: env.exe_str,
            desktop: Arc::new(desktop),
            child,
        }),
        Err(err) => {
            let pure_cancel = cancelled_at_check.load(Ordering::Acquire)
                && is_stopped()
                && err.downcast_ref::<kmscua::RequestCancelled>().is_some();
            if pure_cancel {
                let out = child.shutdown_cooperative("cancelled lazy desktop cleanup");
                return match out.head {
                    None => LaunchOutcome::CancelledClean,
                    Some(ch) => LaunchOutcome::Failed {
                        dir: announced_dir,
                        error: format_sticky_error("", None, Some(&ch), &out.stderr_tail, false),
                        cleanup_error: Some(format_cleanup_error(&ch, &out.stderr_tail)),
                    },
                };
            }
            if !exited_before_cleanup.load(Ordering::Acquire) && matches!(child.try_wait(), Ok(Some(_))) {
                exited_before_cleanup.store(true, Ordering::Release);
            }
            let base = format!("{err:#}");
            let out = child.shutdown_cooperative("failed lazy desktop cleanup");
            let cleanup_head = if announced_dir.is_none() && exited_before_cleanup.load(Ordering::Acquire) {
                None
            } else {
                out.head
            };
            LaunchOutcome::Failed {
                dir: announced_dir,
                error: format_sticky_error(&base, None, cleanup_head.as_deref(), &out.stderr_tail, false),
                cleanup_error: cleanup_head.as_deref().map(|ch| format_cleanup_error(ch, &out.stderr_tail)),
            }
        }
    }
}

pub(crate) fn format_cleanup_error(head: &str, tail: &str) -> String {
    if tail.is_empty() {
        head.to_owned()
    } else if tail.starts_with(" (") {
        format!("{head}{tail}")
    } else {
        format!("{head} ({tail})")
    }
}

pub(crate) fn format_sticky_error(
    primary: &str,
    status: Option<&str>,
    cleanup: Option<&str>,
    tail: &str,
    reconnect_suffix: bool,
) -> String {
    let generic = |m: &str| {
        matches!(
            m,
            "" | "private desktop stopped"
                | "private desktop exited unexpectedly"
                | "private desktop exited during request"
        )
    };
    let mut head = match status {
        Some(sh) if !sh.is_empty() && generic(primary) => sh.to_owned(),
        _ if !primary.is_empty() => primary.to_owned(),
        Some(sh) if !sh.is_empty() => sh.to_owned(),
        _ => "private desktop stopped".to_owned(),
    };
    if let Some(sh) = status.filter(|s| !s.is_empty() && !generic(s) && !head.contains(*s)) {
        head = format!("{head}; {sh}");
    }
    if let Some(ch) = cleanup.filter(|c| !c.is_empty() && !head.contains(*c)) {
        head = format!("{head}; cleanup failed: {ch}");
    }
    if head.len() > 768 {
        let mut end = 768;
        while end > 0 && !head.is_char_boundary(end) {
            end -= 1;
        }
        head.truncate(end);
    }
    if !tail.is_empty() {
        if tail.starts_with(" (") {
            head.push_str(tail);
        } else {
            head.push_str(" (");
            head.push_str(tail);
            head.push(')');
        }
    }
    if reconnect_suffix && !head.contains("reconnect MCP") {
        head.push_str("; reconnect MCP to start a new session");
    }
    head
}
