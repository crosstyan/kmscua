use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::screencopy::{self, Frame};
use anyhow::{bail, ensure, Context, Result};
use kmscua::{
    sample_stroke, Button, CursorInfo, DisplayInfo, ImageFormat, PenPoint, Rect, Reply, Request, Status,
};
use kmscua_pixels::{finish, Shot};
use rustix::fs::{open, openat, Mode, OFlags};
use serde_json::json;

use crate::backend::Backend;
use crate::handedness::Handedness;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

fn validate_private_dir_ancestors(raw: &Path, uid: u32) -> Result<PathBuf> {
    ensure!(!raw.as_os_str().is_empty(), "empty private session directory");
    for comp in raw.components() {
        ensure!(!matches!(comp, Component::ParentDir), "dot-dot traversal refused in {}", raw.display());
    }
    let abs = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir().context("resolve current directory")?.join(raw)
    };
    let mut cleaned = PathBuf::from("/");
    let comps: Vec<_> =
        abs.components().filter(|c| !matches!(c, Component::RootDir | Component::CurDir)).collect();
    for (i, comp) in comps.iter().enumerate() {
        cleaned.push(comp.as_os_str());
        let is_leaf = i + 1 == comps.len();
        let meta = cleaned
            .symlink_metadata()
            .with_context(|| format!("inspect private session path {}", cleaned.display()))?;
        ensure!(
            !meta.file_type().is_symlink(),
            "symlink component refused in private session path {}",
            cleaned.display()
        );
        ensure!(meta.is_dir(), "expected a directory at {}", cleaned.display());
        if !is_leaf {
            ensure!(
                meta.uid() == 0 || meta.uid() == uid,
                "untrusted ancestor owner on {}",
                cleaned.display()
            );
            ensure!(
                (meta.mode() & 0o022) == 0 || (meta.mode() & 0o1000) != 0,
                "writable non-sticky ancestor refused on {}",
                cleaned.display()
            );
        }
    }
    Ok(cleaned)
}

pub struct PrivateDesktop {
    dir: PathBuf,
    dir_pin: Arc<File>,
    sock_pin: Arc<File>,
    sock_id: (u64, u64),
    uid: u32,
    region: Rect,
    tablet: bool,
    pointer: Mutex<(i32, i32)>,
    started: Instant,
    requests_served: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpectedPrivateSession {
    pub dir_id: (u64, u64),
    pub control_id: (u64, u64),
    pub width: u32,
    pub height: u32,
    pub tablet: bool,
}

pub fn is_echild_os_error(err: &std::io::Error) -> bool {
    err.raw_os_error() == Some(rustix::io::Errno::CHILD.raw_os_error())
}

/// Configure an owned/borrowed file descriptor into `O_NONBLOCK` mode.
pub fn set_fd_nonblocking(fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<()> {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    let fl = fcntl_getfl(fd).map_err(std::io::Error::from)?;
    fcntl_setfl(fd, fl | OFlags::NONBLOCK).map_err(std::io::Error::from)
}

/// Returns `true` if `fd` currently has `O_NONBLOCK` set (without mutating its flags).
pub fn is_fd_nonblocking(fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<bool> {
    use rustix::fs::{fcntl_getfl, OFlags};
    Ok(fcntl_getfl(fd).map_err(std::io::Error::from)?.contains(OFlags::NONBLOCK))
}

/// Cancellation handle that wakes an in-flight `ReadyWaitFd` readiness poll.
pub struct ReadyWaitCancel {
    stop: std::os::fd::OwnedFd,
}

impl ReadyWaitCancel {
    pub fn cancel(&self) {
        use std::os::fd::AsRawFd;
        let val: u64 = 1;
        let _ = unsafe { libc::write(self.stop.as_raw_fd(), (&val as *const u64).cast(), 8) };
    }
}

/// Safe duplicated descriptor wrapper for pre-existing `O_NONBLOCK` stdio endpoints.
/// Waits for readiness via `poll()` on `WouldBlock` without mutating shared `F_SETFL` flags.
pub struct ReadyWaitFd {
    fd: std::os::fd::OwnedFd,
    stop: std::os::fd::OwnedFd,
}

impl ReadyWaitFd {
    pub fn dup_borrowed(fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<(Self, ReadyWaitCancel)> {
        use rustix::event::{eventfd, EventfdFlags};
        let dup = rustix::io::fcntl_dupfd_cloexec(fd, 0).map_err(std::io::Error::from)?;
        let stop =
            eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC).map_err(std::io::Error::from)?;
        let cancel_stop = rustix::io::fcntl_dupfd_cloexec(&stop, 0).map_err(std::io::Error::from)?;
        Ok((Self { fd: dup, stop }, ReadyWaitCancel { stop: cancel_stop }))
    }

    pub fn read_waiting(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        use rustix::event::{poll, PollFd, PollFlags};
        use std::os::fd::AsRawFd;
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            if err.kind() != ErrorKind::WouldBlock {
                return Err(err);
            }
            let mut pfds = [
                PollFd::new(&self.stop, PollFlags::IN),
                PollFd::new(&self.fd, PollFlags::IN | PollFlags::HUP | PollFlags::ERR | PollFlags::RDHUP),
            ];
            match poll(&mut pfds, None) {
                Ok(_) => {
                    if !pfds[0].revents().is_empty() {
                        return Err(std::io::Error::new(ErrorKind::Interrupted, "cancelled"));
                    }
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(std::io::Error::from(e)),
            }
        }
    }

    pub fn write_waiting(&self, buf: &[u8]) -> std::io::Result<usize> {
        use rustix::event::{poll, PollFd, PollFlags};
        use std::os::fd::AsRawFd;
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let n = unsafe { libc::write(self.fd.as_raw_fd(), buf.as_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            if err.kind() != ErrorKind::WouldBlock {
                return Err(err);
            }
            let mut pfds = [
                PollFd::new(&self.stop, PollFlags::IN),
                PollFd::new(&self.fd, PollFlags::OUT | PollFlags::HUP | PollFlags::ERR),
            ];
            match poll(&mut pfds, None) {
                Ok(_) => {
                    if !pfds[0].revents().is_empty() {
                        return Err(std::io::Error::new(ErrorKind::Interrupted, "cancelled"));
                    }
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(std::io::Error::from(e)),
            }
        }
    }
}

/// Poll `fd` for readability up to `timeout`; returns `Ok(true)` if readable/HUP/ERR,
/// `Ok(false)` on timeout or `EINTR`.
pub fn poll_fd_readable(fd: std::os::fd::BorrowedFd<'_>, timeout: Duration) -> std::io::Result<bool> {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    let ts = Timespec::try_from(timeout).map_err(|e| std::io::Error::new(ErrorKind::InvalidInput, e))?;
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    match poll(&mut fds, Some(&ts)) {
        Ok(0) => Ok(false),
        Ok(_) => Ok(true),
        Err(e) if e == rustix::io::Errno::INTR => Ok(false),
        Err(e) => Err(std::io::Error::from(e)),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct EmptyReadinessEof;

impl std::fmt::Display for EmptyReadinessEof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("private desktop exited before emitting readiness")
    }
}

impl std::error::Error for EmptyReadinessEof {}

/// Read one bounded `\n`-terminated readiness record (up to `max_bytes` total) followed
/// by clean EOF on `stream`, polling in `<= 50 ms` slices so `on_tick` can check
/// cancellation and child liveness throughout.
pub fn read_bounded_ready_line(
    stream: &mut UnixStream,
    max_bytes: usize,
    deadline: Instant,
    on_tick: &dyn Fn() -> Result<()>,
) -> Result<Vec<u8>> {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};

    stream.set_nonblocking(true)?;
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 512];
    loop {
        on_tick()?;
        let left = deadline.saturating_duration_since(Instant::now());
        ensure!(!left.is_zero(), "timed out waiting for private desktop readiness");
        let slice = left.min(Duration::from_millis(40));
        let ts = Timespec::try_from(slice)?;
        let fd = stream.as_fd();
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        let ready = poll(&mut fds, Some(&ts))?;
        on_tick()?;
        if ready == 0 {
            continue;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                ensure!(
                    buf.len() + n <= max_bytes,
                    "private desktop readiness record exceeded {max_bytes}-byte limit"
                );
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => continue,
            Err(e) => return Err(e).context("read private desktop readiness channel"),
        }
    }
    if buf.is_empty() {
        return Err(EmptyReadinessEof.into());
    }
    ensure!(buf.ends_with(b"\n"), "truncated private desktop readiness record");
    ensure!(
        !buf[..buf.len() - 1].contains(&b'\n'),
        "unexpected trailing lines on private desktop readiness channel"
    );
    Ok(buf)
}

impl PrivateDesktop {
    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_expected_until(dir, None, Instant::now() + DEFAULT_TIMEOUT, &|| false)
    }

    pub fn open_expected_until(
        dir: &Path,
        expected: Option<ExpectedPrivateSession>,
        deadline: Instant,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Self> {
        if is_cancelled() {
            return Err(kmscua::RequestCancelled.into());
        }
        ensure!(Instant::now() < deadline, "timed out opening private desktop");
        let uid = std::fs::metadata("/proc/self")?.uid();
        let dir = validate_private_dir_ancestors(dir, uid)?;
        let sock_path = dir.join("control.sock");
        SocketAddr::from_pathname(&sock_path).map_err(|e| {
            anyhow::anyhow!("invalid private control socket path {}: {e}", sock_path.display())
        })?;
        SocketAddr::from_pathname(dir.join("preview.sock"))
            .map_err(|e| anyhow::anyhow!("private session directory path too long: {e}"))?;

        let dir_fd = open(
            &dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .with_context(|| format!("open private session dir {}", dir.display()))?;
        let dir_pin = Arc::new(File::from(dir_fd));
        let metadata =
            dir_pin.metadata().with_context(|| format!("inspect private session dir {}", dir.display()))?;
        ensure!(
            metadata.is_dir() && metadata.mode() & 0o077 == 0 && metadata.uid() == uid,
            "expected your own private session directory (mode 0700)"
        );
        let dir_id = (metadata.dev(), metadata.ino());
        let path_meta = dir.symlink_metadata()?;
        ensure!(
            (path_meta.dev(), path_meta.ino()) == dir_id,
            "private session directory changed during open"
        );
        if let Some(exp) = expected {
            ensure!(dir_id == exp.dir_id, "private session directory identity mismatch");
        }

        let sock_fd = openat(
            &dir_pin,
            "control.sock",
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .with_context(|| format!("private control socket missing at {}", sock_path.display()))?;
        let sock_pin = Arc::new(File::from(sock_fd));
        let sock_meta = sock_pin.metadata()?;
        ensure!(
            sock_meta.file_type().is_socket() && sock_meta.uid() == uid,
            "expected your own private control socket at {}",
            sock_path.display()
        );
        let sock_id = (sock_meta.dev(), sock_meta.ino());
        if let Some(exp) = expected {
            ensure!(sock_id == exp.control_id, "private control socket identity mismatch");
        }
        let mut session = Self {
            dir,
            dir_pin,
            sock_pin,
            sock_id,
            uid,
            region: Rect { x: 0, y: 0, width: 0, height: 0 },
            tablet: false,
            pointer: Mutex::new((0, 0)),
            started: Instant::now(),
            requests_served: AtomicU64::new(0),
        };
        #[derive(serde::Deserialize)]
        struct Info {
            backend: String,
            width: u32,
            height: u32,
            #[serde(default)]
            tablet: bool,
        }
        let raw_info = session.request_until_cancellable(&["info"], 1024, deadline, is_cancelled)?;
        let info: Info = serde_json::from_slice(&raw_info)?;
        ensure!(
            info.backend == "sway"
                && (160..=4096).contains(&info.width)
                && (120..=4096).contains(&info.height),
            "unsupported private output"
        );
        if let Some(exp) = expected {
            ensure!(
                info.width == exp.width && info.height == exp.height && info.tablet == exp.tablet,
                "private desktop info did not match requested configuration"
            );
        }
        session.verify_socket()?;
        if is_cancelled() {
            return Err(kmscua::RequestCancelled.into());
        }
        session.tablet = info.tablet;
        session.region.width = info.width;
        session.region.height = info.height;
        Ok(session)
    }

    pub fn region(&self) -> Rect {
        self.region
    }

    pub fn socket_pin_id(&self) -> (u64, u64) {
        self.sock_id
    }

    pub fn check_live_pin_status(&self) -> crate::backend::PrivatePinStatus {
        let _keep_open = &self.sock_pin;
        crate::backend::inspect_private_socket_pin_with_uid(
            &self.dir,
            &self.dir_pin,
            Some(self.sock_id),
            Some(self.uid),
        )
    }

    pub fn verify_live_pin(&self) -> Result<()> {
        self.verify_socket()
    }

    fn verify_socket(&self) -> Result<()> {
        match self.check_live_pin_status() {
            crate::backend::PrivatePinStatus::Matching(_) => Ok(()),
            crate::backend::PrivatePinStatus::Replaced => bail!("private session replaced"),
            crate::backend::PrivatePinStatus::Missing => {
                bail!("private desktop control socket disappeared")
            }
            crate::backend::PrivatePinStatus::Indeterminate(detail) => {
                bail!("cannot verify private desktop socket pin: {detail}")
            }
        }
    }

    fn request(&self, args: &[&str], limit: u64) -> Result<Vec<u8>> {
        self.request_with_timeout(args, limit, DEFAULT_TIMEOUT)
    }

    fn query_window_count(&self, budget: Duration) -> Result<u32> {
        use rustix::event::{poll, PollFd, PollFlags, Timespec};

        let deadline = Instant::now() + budget;
        let path = self.dir.join("control.sock");
        self.verify_socket()?;
        let mut conn = kmscua::connect_unix_until(&path, deadline)?;
        self.verify_socket()?;
        conn.set_nonblocking(true)?;

        let req = b"[\"windows\"]";
        let mut written = 0usize;
        while written < req.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "window count write timed out");
            let ts = Timespec::try_from(left)?;
            let fd = conn.as_fd();
            let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
            ensure!(poll(&mut fds, Some(&ts))? > 0, "window count write poll timed out");
            match conn.write(&req[written..]) {
                Ok(0) => bail!("private control closed during write"),
                Ok(n) => written += n,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        conn.shutdown(Shutdown::Write)?;

        const MAX_REPLY: usize = 1 + 128;
        let mut buf = Vec::with_capacity(32);
        let mut chunk = [0u8; 64];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "window count read timed out");
            let ts = Timespec::try_from(left)?;
            let fd = conn.as_fd();
            let mut fds = [PollFd::new(&fd, PollFlags::IN)];
            ensure!(poll(&mut fds, Some(&ts))? > 0, "window count read poll timed out");
            match conn.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    ensure!(buf.len() <= MAX_REPLY, "window count response too large");
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        self.verify_socket()?;
        ensure!(buf.first() == Some(&b'+'), "private desktop rejected windows query");
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WindowsReply {
            count: u32,
        }
        let parsed: WindowsReply = serde_json::from_slice(&buf[1..])?;
        Ok(parsed.count)
    }

    fn request_with_timeout(&self, args: &[&str], limit: u64, timeout: Duration) -> Result<Vec<u8>> {
        self.request_until_cancellable(args, limit, Instant::now() + timeout, &|| false)
    }

    fn request_until_cancellable(
        &self,
        args: &[&str],
        limit: u64,
        deadline: Instant,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>> {
        use rustix::event::{poll, PollFd, PollFlags, Timespec};

        if is_cancelled() {
            return Err(kmscua::RequestCancelled.into());
        }
        let path = self.dir.join("control.sock");
        self.verify_socket()?;
        let mut conn = kmscua::connect_unix_cancellable(&path, deadline, is_cancelled)
            .with_context(|| format!("connect to private desktop at {}", path.display()))?;
        self.verify_socket()?;
        conn.set_nonblocking(true)?;

        let req = serde_json::to_vec(args)?;
        let mut written = 0usize;
        while written < req.len() {
            if is_cancelled() {
                return Err(kmscua::RequestCancelled.into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "private control request write timed out");
            let slice = left.min(Duration::from_millis(40));
            let ts = Timespec::try_from(slice)?;
            let fd = conn.as_fd();
            let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
            let ready = poll(&mut fds, Some(&ts))?;
            if is_cancelled() {
                return Err(kmscua::RequestCancelled.into());
            }
            if ready == 0 {
                continue;
            }
            match conn.write(&req[written..]) {
                Ok(0) => bail!("private control closed during write"),
                Ok(n) => written += n,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        conn.shutdown(Shutdown::Write)?;

        let max_total = usize::try_from(limit.saturating_add(1)).unwrap_or(usize::MAX - 1);
        let err_cap = 1usize + 512usize;
        let mut buf = Vec::with_capacity(64);
        let mut chunk = [0u8; 4096];
        loop {
            if is_cancelled() {
                return Err(kmscua::RequestCancelled.into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "private control response read timed out");
            let slice = left.min(Duration::from_millis(40));
            let ts = Timespec::try_from(slice)?;
            let fd = conn.as_fd();
            let mut fds = [PollFd::new(&fd, PollFlags::IN)];
            let ready = poll(&mut fds, Some(&ts))?;
            if is_cancelled() {
                return Err(kmscua::RequestCancelled.into());
            }
            if ready == 0 {
                continue;
            }
            match conn.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let is_err = buf.first().or_else(|| chunk[..n].first()) == Some(&b'-');
                    if is_err {
                        let keep = err_cap.saturating_sub(buf.len());
                        buf.extend_from_slice(&chunk[..n.min(keep)]);
                        if buf.len() >= err_cap {
                            break;
                        }
                    } else {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.first() == Some(&b'+') {
                            ensure!(buf.len() - 1 <= max_total, "private response too large");
                            ensure!((buf.len() - 1) as u64 <= limit, "private response too large");
                        } else if buf.len() > err_cap {
                            bail!("invalid private control response");
                        }
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        self.verify_socket()?;
        let Some((&status, rest)) = buf.split_first() else {
            bail!("unexpected EOF from private desktop control socket");
        };
        if status != b'+' {
            let msg = String::from_utf8_lossy(&rest[..rest.len().min(512)]).trim().to_owned();
            if msg.is_empty() {
                bail!("private desktop refused request");
            } else {
                bail!("private desktop refused request: {msg}");
            }
        }
        ensure!(rest.len() as u64 <= limit, "private response too large");
        Ok(rest.to_vec())
    }

    pub fn capture(&self, region: Option<Rect>, cursor: bool) -> Result<Frame> {
        let deadline = Instant::now() + DEFAULT_TIMEOUT;
        let r = region.unwrap_or(self.region);
        ensure!(
            kmscua_pixels::clamp_rect(r, self.region.width, self.region.height) == Some(r),
            "screenshot region outside private desktop"
        );
        let path = self.request_until_cancellable(&["screencopy"], 108, deadline, &|| false)?;
        let path = Path::new(std::ffi::OsStr::from_bytes(&path));
        ensure!(path.is_absolute(), "expected a private Wayland socket");
        SocketAddr::from_pathname(path)
            .map_err(|e| anyhow::anyhow!("invalid private Wayland socket {}: {e}", path.display()))?;
        let wl_pin = File::from(
            open(path, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
                .with_context(|| format!("inspect private Wayland socket {}", path.display()))?,
        );
        let wl_meta = wl_pin.metadata()?;
        ensure!(
            wl_meta.file_type().is_socket() && wl_meta.uid() == self.uid,
            "expected an owned private Wayland socket at {}",
            path.display()
        );
        let socket = kmscua::connect_unix_until(path, deadline)
            .with_context(|| format!("connect to private Wayland socket {}", path.display()))?;
        let after = path.symlink_metadata()?;
        ensure!(
            after.file_type().is_socket() && (after.dev(), after.ino()) == (wl_meta.dev(), wl_meta.ino()),
            "private Wayland socket changed during connect"
        );
        self.verify_socket()?;
        screencopy::capture(socket, r, cursor, deadline)
    }

    pub fn focus_json(&self) -> Result<serde_json::Value> {
        let raw = self.request(&["focus"], 65536)?;
        serde_json::from_slice(&raw).context("decode private desktop focus JSON")
    }

    pub fn focused_window_id(&self) -> Result<Option<u64>> {
        let info = self.focus_json()?;
        Ok(info["id"].as_u64())
    }

    pub fn guarded_request(&self, window_id: u64, args: &[&str]) -> Result<()> {
        let id = window_id.to_string();
        let mut cmd = Vec::with_capacity(args.len() + 2);
        cmd.push("guard");
        cmd.push(id.as_str());
        cmd.extend_from_slice(args);
        self.send_ok(&cmd)
    }

    fn send_ok(&self, args: &[&str]) -> Result<()> {
        ensure!(self.request(args, 16)? == b"OK\n", "unexpected private input acknowledgement");
        Ok(())
    }

    fn pen(
        &self,
        points: &[PenPoint],
        smooth: bool,
        duration: Option<f32>,
        eraser: bool,
        modifiers: &[String],
    ) -> Result<Reply> {
        ensure!(self.tablet, "stylus input requires cuad or a private desktop started with --tablet");
        ensure!(modifiers.is_empty(), "private tablet does not support keyboard modifiers");
        let frames = sample_stroke(points, smooth, duration)?;
        let mut samples = Vec::with_capacity(frames.len());
        for (time, p) in frames {
            ensure!(
                (p.x as u32) < self.region.width && (p.y as u32) < self.region.height,
                "pen point ({}, {}) outside private desktop",
                p.x,
                p.y
            );
            samples.push((time.as_micros() as u64, p.x, p.y, p.pressure, p.tilt_x, p.tilt_y));
        }
        #[derive(serde::Serialize)]
        struct Stroke {
            eraser: bool,
            samples: Vec<(u64, i32, i32, f32, i32, i32)>,
        }
        let body = serde_json::to_string(&Stroke { eraser, samples })?;
        let reply = self.request_with_timeout(&["pen", &body], 16, Duration::from_secs(20))?;
        ensure!(reply == b"OK\n", "unexpected private tablet acknowledgement");
        let last = points.last().unwrap();
        *self.pointer.lock().unwrap() = (last.x, last.y);
        Ok(Reply::ok(json!({}), Vec::new()))
    }

    fn display_info(&self) -> DisplayInfo {
        DisplayInfo {
            name: "SWAY-1".into(),
            crtc_id: 1,
            connector_id: 1,
            x: 0,
            y: 0,
            width: self.region.width,
            height: self.region.height,
            refresh_hz: 60,
            active: true,
            primary: true,
            desktop: Some(self.region),
            scale: 1.0,
        }
    }

    fn status(&self) -> Status {
        Status {
            layout_rev: 1,
            seat: None,
            version: env!("CARGO_PKG_VERSION").into(),
            build_id: env!("KMSCUA_BUILD_ID").into(),
            build: env!("KMSCUA_BUILD").into(),
            uptime_s: self.started.elapsed().as_secs(),
            gpu_driver: Some("sway-headless".into()),
            displays: vec![self.display_info()],
            desktop: self.region,
            layout: Some("private".into()),
            pointer_device: "private-sway-pointer".into(),
            keyboard_device: "private-sway-keyboard".into(),
            pen_device: if self.tablet { "private-sway-tablet".into() } else { String::new() },
            cursor_supported: true,
            requests_served: self.requests_served.load(Ordering::Relaxed),
        }
    }

    fn button_name(b: Button) -> &'static str {
        match b {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
        }
    }

    fn grab(&self, region: Option<Rect>, cursor: bool) -> Result<Shot<memmap2::MmapMut>> {
        let start = Instant::now();
        self.capture(region, cursor)?.into_shot(start)
    }

    fn screenshot(
        &self,
        max_side: Option<u32>,
        format: ImageFormat,
        quality: Option<u8>,
        region: Option<Rect>,
        cursor: bool,
    ) -> Result<Reply> {
        ensure!(max_side != Some(0), "max_side must be > 0");
        let (mut info, payload) = finish(self.grab(region, cursor)?, max_side, format, quality)?;
        info.layout_rev = 1;
        let data = serde_json::to_value(info)?;
        Ok(Reply::ok(data, payload))
    }

    fn format_focus(info: &serde_json::Value) -> String {
        let id = info["id"].as_u64();
        let pid = info["pid"].as_u64();
        let app_id = info["app_id"].as_str();
        let title = info["title"].as_str();
        if id.is_none() && pid.is_none() && app_id.is_none() && title.is_none() {
            return "No focused window in private desktop\n".into();
        }
        let mut out = String::new();
        if let Some(app) = app_id {
            out.push_str(&format!("App: {app}\n"));
        }
        if let Some(t) = title {
            out.push_str(&format!("Window: \"{t}\"\n"));
        }
        let mut meta = Vec::new();
        if let Some(id) = id {
            meta.push(format!("id={id}"));
        }
        if let Some(pid) = pid {
            meta.push(format!("pid={pid}"));
        }
        if !meta.is_empty() {
            out.push_str(&format!("Metadata: {}\n", meta.join(", ")));
        }
        out
    }
}

impl Backend for PrivateDesktop {
    fn sample(&self, region: Option<Rect>) -> Result<image::RgbaImage> {
        kmscua_pixels::downscale_to(&self.grab(region, false)?.rgba, crate::backend::SAMPLE_SIZE)
    }

    fn call(&self, req: &Request) -> Result<Reply> {
        self.requests_served.fetch_add(1, Ordering::Relaxed);
        match req {
            Request::Ping => {
                self.verify_socket()?;
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::Status => Ok(Reply::ok(serde_json::to_value(self.status())?, Vec::new())),
            Request::Displays => Ok(Reply::ok(serde_json::to_value(vec![self.display_info()])?, Vec::new())),
            Request::Cursor => {
                let (x, y) = *self.pointer.lock().unwrap();
                let info = CursorInfo { visible: true, x, y, hot_x: 0, hot_y: 0, width: 0, height: 0 };
                Ok(Reply::ok(serde_json::to_value(info)?, Vec::new()))
            }
            Request::Screenshot { max_side, format, quality, region, cursor } => {
                self.screenshot(*max_side, *format, *quality, *region, cursor.unwrap_or(true))
            }
            Request::PointerMove { x, y } => {
                self.send_ok(&["move", &x.to_string(), &y.to_string()])?;
                *self.pointer.lock().unwrap() = (*x, *y);
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::Click { x, y, button, count, modifiers } => {
                ensure!(
                    modifiers.is_empty(),
                    "private desktop does not support modifier keys on pointer click"
                );
                self.send_ok(&[
                    "click",
                    &x.to_string(),
                    &y.to_string(),
                    Self::button_name(*button),
                    &count.to_string(),
                ])?;
                *self.pointer.lock().unwrap() = (*x, *y);
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::PenClick { x, y, pressure, tilt_x, tilt_y, eraser, modifiers } => {
                let point = PenPoint { x: *x, y: *y, pressure: *pressure, tilt_x: *tilt_x, tilt_y: *tilt_y };
                self.pen(&[point], false, None, *eraser, modifiers)
            }
            Request::PenStroke { points, eraser, smooth, duration, modifiers } => {
                self.pen(points, *smooth, *duration, *eraser, modifiers)
            }
            Request::Drag { from_x, from_y, to_x, to_y, button, modifiers, .. } => {
                ensure!(modifiers.is_empty(), "private desktop does not support modifier keys on drag");
                self.send_ok(&[
                    "drag",
                    &from_x.to_string(),
                    &from_y.to_string(),
                    &to_x.to_string(),
                    &to_y.to_string(),
                    Self::button_name(*button),
                ])?;
                *self.pointer.lock().unwrap() = (*to_x, *to_y);
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::Scroll { x, y, dx, dy, modifiers } => {
                ensure!(modifiers.is_empty(), "private desktop does not support modifier keys on scroll");
                self.send_ok(&["scroll", &x.to_string(), &y.to_string(), &dx.to_string(), &dy.to_string()])?;
                *self.pointer.lock().unwrap() = (*x, *y);
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::KeyCombo { keys } => {
                ensure!(!keys.is_empty(), "key combo cannot be empty");
                self.send_ok(&["key", &keys.join("+")])?;
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::Type { text, .. } => {
                self.send_ok(&["type", text])?;
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::InputIdle | Request::ReleaseAll => Ok(Reply::ok(json!({"idle": true}), Vec::new())),
            Request::Guarded { layout_rev, action } => {
                ensure!(
                    *layout_rev == 1,
                    "display layout changed since observation, take another screenshot"
                );
                ensure!(
                    matches!(
                        action.as_ref(),
                        Request::PointerMove { .. }
                            | Request::Click { .. }
                            | Request::Drag { .. }
                            | Request::PenClick { .. }
                            | Request::PenStroke { .. }
                            | Request::Scroll { .. }
                            | Request::KeyCombo { .. }
                            | Request::Type { .. }
                    ),
                    "expected one complete input gesture"
                );
                self.call(action)
            }
            Request::Wake => bail!("wake is not supported on a private desktop"),
            Request::SetLayout { .. } => bail!("layout is not supported on a private desktop"),
            Request::PointerButton { .. } | Request::Key { .. } | Request::KeyHold { .. } => {
                bail!("low-level press/release/hold is not supported on a private desktop")
            }
            Request::Stream { .. } | Request::ActivityWatch => {
                bail!("stream and activity watch are only supported on physical cuad")
            }
        }
    }

    fn supports_holds(&self) -> bool {
        false
    }

    fn requires_layout_guard(&self) -> bool {
        true
    }

    fn supports_pen(&self) -> bool {
        self.tablet
    }

    fn types_unicode(&self) -> bool {
        true
    }

    fn handedness(&self) -> Option<Handedness> {
        Some(Handedness::normal("private sway desktop"))
    }

    fn endpoint(&self) -> crate::backend::Endpoint {
        crate::backend::Endpoint::Private {
            dir: self.dir.clone(),
            dir_pin: self.dir_pin.clone(),
            original_pin: self.sock_pin.clone(),
        }
    }

    fn window_count(&self) -> Option<u32> {
        self.query_window_count(Duration::from_millis(150)).ok()
    }

    fn backend_info(&self) -> crate::backend::BackendInfo {
        crate::backend::BackendInfo::SWAY
    }

    fn focused(&self) -> Option<Result<String>> {
        Some(self.focus_json().map(|v| Self::format_focus(&v)))
    }

    fn doctor(&self, buttons: Option<Handedness>) -> String {
        let info = self.backend_info();
        let report = match self.verify_socket().and_then(|()| self.focus_json()) {
            Ok(focus) => json!({
                "backend": info.id,
                "tier": info.tier.as_u8(),
                "client_build": env!("KMSCUA_BUILD"),
                "private_dir": self.dir.display().to_string(),
                "daemon": self.status(),
                "focus": focus,
                "can_screenshot": true,
                "can_input": true,
                "can_pen": self.tablet,
                "can_paste_unicode": true,
                "buttons": buttons,
                "notes": [],
            }),
            Err(error) => {
                let detail = format!("{error:#}");
                json!({
                    "backend": info.id,
                    "tier": info.tier.as_u8(),
                    "client_build": env!("KMSCUA_BUILD"),
                    "private_dir": self.dir.display().to_string(),
                    "daemon": null,
                    "daemon_error": detail,
                    "focus": null,
                    "can_screenshot": false,
                    "can_input": false,
                    "can_pen": false,
                    "can_paste_unicode": false,
                    "buttons": buttons,
                    "notes": [format!("private desktop unavailable at {}: {detail}", self.dir.display())],
                })
            }
        };
        serde_json::to_string_pretty(&report).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::thread;

    struct MockPrivate {
        dir: tempfile::TempDir,
        commands: mpsc::Receiver<Vec<String>>,
        handle: Option<thread::JoinHandle<Result<()>>>,
    }

    impl MockPrivate {
        fn start(tablet: bool) -> Result<Self> {
            let dir =
                tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).tempdir()?;
            let listener = UnixListener::bind(dir.path().join("control.sock"))?;
            let (tx, commands) = mpsc::channel();
            let handle = thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream?;
                    let mut body = Vec::new();
                    if stream.read_to_end(&mut body)? == 0 {
                        break;
                    }
                    let args: Vec<String> = serde_json::from_slice(&body)?;
                    let reply = match args[0].as_str() {
                        "info" => {
                            json!({"backend":"sway","width":320,"height":200,"tablet":tablet}).to_string()
                        }
                        "focus" => {
                            json!({"id":42,"pid":1234,"app_id":"demo.app","title":"Hello"}).to_string()
                        }
                        "move" | "click" | "drag" | "scroll" | "key" | "type" | "pen" => "OK\n".into(),
                        _ => bail!("unexpected command {args:?}"),
                    };
                    tx.send(args)?;
                    write!(stream, "+{reply}")?;
                }
                Ok(())
            });
            Ok(Self { dir, commands, handle: Some(handle) })
        }
    }

    impl Drop for MockPrivate {
        fn drop(&mut self) {
            drop(UnixStream::connect(self.dir.path().join("control.sock")));
            let result = self.handle.take().unwrap().join();
            if !thread::panicking() {
                result.unwrap().unwrap();
            }
        }
    }

    #[test]
    fn private_pen_sends_one_validated_timeline() -> Result<()> {
        let mock = MockPrivate::start(true)?;
        let desk = PrivateDesktop::open(mock.dir.path())?;
        assert!(desk.supports_pen());
        assert!(!desk.status().pen_device.is_empty());
        let p = PenPoint { x: 2, y: 3, pressure: 0.25, tilt_x: 1, tilt_y: -3 };
        let end = PenPoint { x: 80, y: 10, pressure: 1.0, ..p };
        assert!(desk.pen(&[p], false, None, false, &["shift".into()]).is_err());
        assert!(desk.pen(&[p, PenPoint { x: -1, ..end }], true, None, false, &[]).is_err());
        desk.call(&Request::PenStroke {
            points: vec![p, end],
            smooth: true,
            duration: Some(0.125),
            eraser: true,
            modifiers: vec![],
        })?;
        let commands = mock.commands.try_iter().collect::<Vec<_>>();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[1][0], "pen");
        let stroke: serde_json::Value = serde_json::from_str(&commands[1][1])?;
        assert_eq!(stroke["eraser"], true);
        let frames = stroke["samples"].as_array().unwrap();
        assert_eq!(frames.len(), 17);
        assert_eq!(frames[0], json!([0, 2, 3, 0.25, 1, -3]));
        assert_eq!(frames[16], json!([125000, 80, 10, 1.0, 1, -3]));
        Ok(())
    }

    #[test]
    fn backend_status_displays_cursor_input_screenshot_and_focus() -> Result<()> {
        let mock = MockPrivate::start(false)?;
        let desk = PrivateDesktop::open(mock.dir.path())?;
        assert!(desk.types_unicode());
        assert!(desk.handedness().is_some_and(|h| !h.swapped));

        let status: Status = desk.call(&Request::Status)?.data()?;
        assert_eq!(status.layout_rev, 1);
        assert!(status.pen_device.is_empty());
        let err = desk
            .call(&Request::PenStroke {
                points: vec![kmscua::PenPoint { x: 5, y: 7, pressure: 0.5, tilt_x: 0, tilt_y: 0 }],
                smooth: false,
                duration: None,
                eraser: true,
                modifiers: vec![],
            })
            .unwrap_err();
        assert!(err.to_string().contains("stylus input requires cuad"));
        assert_eq!(status.pointer_device, "private-sway-pointer");
        assert_eq!(status.keyboard_device, "private-sway-keyboard");
        assert_eq!(status.displays.len(), 1);
        assert_eq!(status.displays[0].name, "SWAY-1");
        assert_eq!(status.displays[0].desktop, Some(Rect { x: 0, y: 0, width: 320, height: 200 }));

        let displays: Vec<DisplayInfo> = desk.call(&Request::Displays)?.data()?;
        assert_eq!(displays.len(), 1);
        assert_eq!(displays[0].name, "SWAY-1");

        let cur: CursorInfo = desk.call(&Request::Cursor)?.data()?;
        assert_eq!((cur.x, cur.y), (0, 0));

        desk.call(&Request::PointerMove { x: 50, y: 30 })?;
        let cur: CursorInfo = desk.call(&Request::Cursor)?.data()?;
        assert_eq!((cur.x, cur.y), (50, 30));

        desk.call(&Request::Click { x: 60, y: 40, button: Button::Right, count: 2, modifiers: vec![] })?;
        let cur: CursorInfo = desk.call(&Request::Cursor)?.data()?;
        assert_eq!((cur.x, cur.y), (60, 40));

        desk.call(&Request::InputIdle)?;
        crate::type_text(&desk, "plain")?;
        desk.call(&Request::Guarded {
            layout_rev: 1,
            action: Box::new(Request::Type { text: "héllo".into(), delay_ms: None }),
        })?;
        assert!(desk
            .call(&Request::Guarded {
                layout_rev: 2,
                action: Box::new(Request::Type { text: "stale".into(), delay_ms: None }),
            })
            .is_err());
        assert!(desk.status().seat.is_none());

        desk.call(&Request::KeyCombo { keys: vec!["ctrl".into(), "s".into()] })?;

        assert!(desk.screenshot(Some(0), ImageFormat::Png, None, None, false).is_err());
        assert!(desk.capture(Some(Rect { x: 1, y: 0, width: u32::MAX, height: 1 }), false).is_err());

        let focus = desk.focused().unwrap()?;
        assert!(focus.contains("demo.app") && focus.contains("Hello") && focus.contains("42"));

        let commands: Vec<_> = mock.commands.try_iter().map(|args| args.join(" ")).collect();
        assert_eq!(
            commands,
            ["info", "move 50 30", "click 60 40 right 2", "type plain", "type héllo", "key ctrl+s", "focus"]
        );
        Ok(())
    }

    #[test]
    fn pinned_socket_rejects_symlinks_long_paths_and_replacement() -> Result<()> {
        let mock = MockPrivate::start(false)?;
        let desk = PrivateDesktop::open(mock.dir.path())?;

        // Symlinked directory must be rejected.
        let link_parent = tempfile::tempdir()?;
        let sym = link_parent.path().join("sym");
        std::os::unix::fs::symlink(mock.dir.path(), &sym)?;
        let sym_err = PrivateDesktop::open(&sym).err().expect("symlink must fail").to_string();
        assert!(sym_err.contains("symlink"), "{sym_err}");

        // Overlong (>107B socket) directory must be rejected.
        let long_parent =
            tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).tempdir()?;
        let long_dir = long_parent.path().join("d".repeat(105));
        std::fs::create_dir(&long_dir)?;
        std::fs::set_permissions(&long_dir, std::fs::Permissions::from_mode(0o700))?;
        assert!(PrivateDesktop::open(&long_dir).is_err());

        // Stop MockPrivate's background listener with an empty wakeup before unlinking control.sock
        // so MockPrivate::drop's join() does not block after the socket path is rebound.
        drop(UnixStream::connect(&mock.dir.path().join("control.sock"))?);

        // Replacing control.sock invalidates the held pin immediately before sending bytes.
        let sock_path = mock.dir.path().join("control.sock");
        std::fs::remove_file(&sock_path)?;
        let _replacement = UnixListener::bind(&sock_path)?;
        let err = desk.call(&Request::Ping).unwrap_err().to_string();
        assert!(err.contains("private session replaced"), "{err}");
        let move_err = desk.call(&Request::PointerMove { x: 1, y: 1 }).unwrap_err().to_string();
        assert!(move_err.contains("private session replaced"), "{move_err}");
        Ok(())
    }

    #[test]
    fn window_count_handles_exact_frames_legacy_errors_malformed_json_and_150ms_timeout() -> Result<()> {
        let serve_once = |reply_fn: Box<dyn FnOnce() -> Vec<u8> + Send>| -> Result<Option<u32>> {
            let dir =
                tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).tempdir()?;
            let listener = UnixListener::bind(dir.path().join("control.sock"))?;
            let handle = thread::spawn(move || -> Result<()> {
                let mut f = Some(reply_fn);
                for stream in listener.incoming() {
                    let mut stream = stream?;
                    let mut body = Vec::new();
                    if stream.read_to_end(&mut body)? == 0 {
                        break;
                    }
                    let args: Vec<String> = serde_json::from_slice(&body)?;
                    match args[0].as_str() {
                        "info" => {
                            write!(stream, "+{}", json!({"backend":"sway","width":320,"height":200}))?;
                        }
                        "windows" => {
                            let bytes = f.take().unwrap()();
                            let _ = stream.write_all(&bytes);
                            break;
                        }
                        other => bail!("unexpected {other}"),
                    }
                }
                Ok(())
            });
            let desk = PrivateDesktop::open(dir.path())?;
            let t0 = Instant::now();
            let out = desk.window_count();
            let elapsed = t0.elapsed();
            assert!(elapsed < Duration::from_millis(250), "window_count took {elapsed:?}");
            let _ = handle.join().unwrap();
            Ok(out)
        };

        assert_eq!(serve_once(Box::new(|| b"+{\"count\":0}\n".to_vec()))?, Some(0));
        assert_eq!(serve_once(Box::new(|| b"+{\"count\":3}\n".to_vec()))?, Some(3));
        // Old launcher rejecting `windows`:
        assert_eq!(serve_once(Box::new(|| b"-invalid private desktop command or arguments".to_vec()))?, None);
        // Negative, extra fields, or oversized (>128B JSON) responses:
        assert_eq!(serve_once(Box::new(|| b"+{\"count\":-1}\n".to_vec()))?, None);
        assert_eq!(serve_once(Box::new(|| b"+{\"count\":0,\"title\":\"leak\"}\n".to_vec()))?, None);
        assert_eq!(
            serve_once(Box::new(|| {
                let pad = " ".repeat(140);
                format!("+{{\"count\":0{pad}}}\n").into_bytes()
            }))?,
            None
        );
        // Hung launcher sleeping 400ms must time out within ~150ms without blocking screenshot!
        assert_eq!(
            serve_once(Box::new(|| {
                thread::sleep(Duration::from_millis(400));
                b"+{\"count\":0}\n".to_vec()
            }))?,
            None
        );
        Ok(())
    }

    #[test]
    fn single_read_oversized_error_reply_truncates_instead_of_corrupting() -> Result<()> {
        let dir = tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).tempdir()?;
        let listener = UnixListener::bind(dir.path().join("control.sock"))?;
        let handle = thread::spawn(move || -> Result<()> {
            for stream in listener.incoming() {
                let mut stream = stream?;
                let mut body = Vec::new();
                if stream.read_to_end(&mut body)? == 0 {
                    break;
                }
                let args: Vec<String> = serde_json::from_slice(&body)?;
                match args[0].as_str() {
                    "info" => {
                        write!(stream, "+{}", json!({"backend":"sway","width":320,"height":200}))?;
                    }
                    _ => {
                        let big_err = format!("-long error detail {}", "x".repeat(1200));
                        let _ = stream.write_all(big_err.as_bytes());
                        break;
                    }
                }
            }
            Ok(())
        });
        let desk = PrivateDesktop::open(dir.path())?;
        let err = desk.call(&Request::PointerMove { x: 1, y: 1 }).unwrap_err().to_string();
        assert!(
            err.contains("private desktop refused request: long error detail"),
            "oversized single-read '-' error was corrupted: {err}"
        );
        let _ = handle.join().unwrap();
        Ok(())
    }
}
