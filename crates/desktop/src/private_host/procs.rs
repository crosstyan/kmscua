use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use rustix::event::{eventfd, poll, EventfdFlags, PollFd, PollFlags, Timespec};
use rustix::fs::{open, Mode, OFlags};

use super::paths::{current_uid, diag, peer_cred, random_hex, set_cloexec};
use super::server::{recv_until_eof_or_limit, sendall_bounded};

const SO_PEERPIDFD: libc::c_int = 77;

#[derive(Debug, Clone, Copy)]
pub struct AbortedBySignal;

impl std::fmt::Display for AbortedBySignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("private desktop stopping")
    }
}

impl std::error::Error for AbortedBySignal {}

pub fn is_aborted(err: &anyhow::Error) -> bool {
    err.downcast_ref::<AbortedBySignal>().is_some()
}

#[derive(Debug)]
pub struct ProcInspectError(pub String);

impl std::fmt::Display for ProcInspectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProcInspectError {}

struct StopInner {
    first_signal: AtomicI32,
    signal_count: AtomicU64,
    eof_seen: AtomicBool,
    wake_fd: OwnedFd,
    sig_fd: Option<OwnedFd>,
    saved_child_mask: Option<libc::sigset_t>,
}

#[derive(Clone)]
pub struct StopControl(Arc<StopInner>);

pub struct StopGuard {
    pub control: StopControl,
    old_mask: Option<libc::sigset_t>,
}

impl Drop for StopGuard {
    fn drop(&mut self) {
        if let Some(ref mask) = self.old_mask {
            unsafe {
                libc::pthread_sigmask(libc::SIG_SETMASK, mask, std::ptr::null_mut());
            }
        }
    }
}

fn wake_eventfd(fd: BorrowedFd<'_>) {
    let val: u64 = 1;
    let _ = unsafe { libc::write(fd.as_raw_fd(), (&val as *const u64).cast(), 8) };
}

fn drain_eventfd(fd: BorrowedFd<'_>) {
    let mut val: u64 = 0;
    loop {
        let rc = unsafe { libc::read(fd.as_raw_fd(), (&mut val as *mut u64).cast(), 8) };
        if rc <= 0 {
            break;
        }
    }
}

impl StopControl {
    pub fn new_uninstalled() -> Result<Self> {
        let wake_fd = eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)
            .map_err(std::io::Error::from)
            .context("create wake eventfd")?;
        Ok(Self(Arc::new(StopInner {
            first_signal: AtomicI32::new(0),
            signal_count: AtomicU64::new(0),
            eof_seen: AtomicBool::new(false),
            wake_fd,
            sig_fd: None,
            saved_child_mask: None,
        })))
    }

    /// Reset `SIGCHLD` to `SIG_DFL`, block `CHLD|TERM|INT|HUP` before worker threads start,
    /// and open a nonblocking `signalfd`. Restores the previous signal mask when `StopGuard` drops.
    pub fn install_for_start() -> Result<StopGuard> {
        unsafe {
            libc::signal(libc::SIGCHLD, libc::SIG_DFL);
        }
        let mut mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut old_mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGCHLD);
            libc::sigaddset(&mut mask, libc::SIGTERM);
            libc::sigaddset(&mut mask, libc::SIGINT);
            libc::sigaddset(&mut mask, libc::SIGHUP);
            let rc = libc::pthread_sigmask(libc::SIG_BLOCK, &mask, &mut old_mask);
            ensure!(rc == 0, "pthread_sigmask failed with {rc}");
        }
        let raw_sfd = unsafe { libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC) };
        if raw_sfd < 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::pthread_sigmask(libc::SIG_SETMASK, &old_mask, std::ptr::null_mut());
            }
            return Err(err).context("signalfd failed");
        }
        let sig_fd = unsafe { OwnedFd::from_raw_fd(raw_sfd) };
        let wake_fd = match eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC) {
            Ok(fd) => fd,
            Err(e) => {
                unsafe {
                    libc::pthread_sigmask(libc::SIG_SETMASK, &old_mask, std::ptr::null_mut());
                }
                return Err(std::io::Error::from(e)).context("create wake eventfd");
            }
        };
        let control = Self(Arc::new(StopInner {
            first_signal: AtomicI32::new(0),
            signal_count: AtomicU64::new(0),
            eof_seen: AtomicBool::new(false),
            wake_fd,
            sig_fd: Some(sig_fd),
            saved_child_mask: Some(old_mask),
        }));
        Ok(StopGuard { control, old_mask: Some(old_mask) })
    }

    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.0.wake_fd.as_fd()
    }

    pub fn sig_fd(&self) -> Option<BorrowedFd<'_>> {
        self.0.sig_fd.as_ref().map(AsFd::as_fd)
    }

    pub fn poll_stop_fds(&self) -> Vec<BorrowedFd<'_>> {
        let mut fds = Vec::with_capacity(2);
        fds.push(self.wake_fd());
        if let Some(sfd) = self.sig_fd() {
            fds.push(sfd);
        }
        fds
    }

    pub fn saved_child_mask(&self) -> Option<libc::sigset_t> {
        self.0.saved_child_mask
    }

    pub fn drain(&self) {
        drain_eventfd(self.0.wake_fd.as_fd());
        if let Some(ref sfd) = self.0.sig_fd {
            let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
            let sz = std::mem::size_of::<libc::signalfd_siginfo>();
            let mut woke = false;
            loop {
                let n = unsafe {
                    libc::read(sfd.as_raw_fd(), (&mut info as *mut libc::signalfd_siginfo).cast(), sz)
                };
                if n != sz as isize {
                    break;
                }
                let sig = info.ssi_signo as i32;
                if matches!(sig, libc::SIGTERM | libc::SIGINT | libc::SIGHUP) {
                    let _ = self.0.first_signal.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
                    self.0.signal_count.fetch_add(1, Ordering::SeqCst);
                    woke = true;
                }
            }
            if woke {
                wake_eventfd(self.0.wake_fd.as_fd());
            }
        }
    }

    pub fn record_eof(&self) {
        self.0.eof_seen.store(true, Ordering::SeqCst);
        wake_eventfd(self.0.wake_fd.as_fd());
    }

    pub fn record_signal(&self, sig: i32) {
        let _ = self.0.first_signal.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
        self.0.signal_count.fetch_add(1, Ordering::SeqCst);
        wake_eventfd(self.0.wake_fd.as_fd());
    }

    pub fn is_stopping(&self) -> bool {
        self.drain();
        self.0.first_signal.load(Ordering::Acquire) != 0 || self.0.eof_seen.load(Ordering::Acquire)
    }

    pub fn first_signal(&self) -> Option<i32> {
        self.drain();
        let s = self.0.first_signal.load(Ordering::Acquire);
        (s != 0).then_some(s)
    }

    pub fn signal_count(&self) -> u64 {
        self.drain();
        self.0.signal_count.load(Ordering::Acquire)
    }

    pub fn eof_seen(&self) -> bool {
        self.0.eof_seen.load(Ordering::Acquire)
    }

    pub fn stop_exit_code(&self) -> i32 {
        match self.first_signal() {
            Some(sig) => 128 + sig,
            None => 0,
        }
    }

    pub fn check_live(&self) -> Result<()> {
        if self.is_stopping() {
            return Err(AbortedBySignal.into());
        }
        Ok(())
    }

    pub fn wait_interruptible(&self, dur: Duration) -> Result<()> {
        self.check_live()?;
        let wake_fd = self.wake_fd();
        let ts = Timespec::try_from(dur)?;
        let res = if let Some(sfd) = self.sig_fd() {
            let mut fds = [PollFd::new(&wake_fd, PollFlags::IN), PollFd::new(&sfd, PollFlags::IN)];
            poll(&mut fds, Some(&ts))
        } else {
            let mut fds = [PollFd::new(&wake_fd, PollFlags::IN)];
            poll(&mut fds, Some(&ts))
        };
        match res {
            Ok(0) => {}
            Ok(_) => self.drain(),
            Err(rustix::io::Errno::INTR) => self.drain(),
            Err(e) => return Err(std::io::Error::from(e).into()),
        }
        self.check_live()
    }
}

/// Poll caller-supplied `(fd, flags)` alongside `StopControl`'s `wake_fd` and `sig_fd`,
/// returning each caller entry's `revents` (and draining `StopControl` automatically).
pub fn poll_with_stop(
    stop: &StopControl,
    fds: &[(BorrowedFd<'_>, PollFlags)],
    timeout: Duration,
) -> Result<Vec<PollFlags>> {
    let mut all: Vec<PollFd<'_>> = Vec::with_capacity(fds.len() + 2);
    for &(fd, flags) in fds {
        all.push(PollFd::from_borrowed_fd(fd, flags));
    }
    let wake_idx = all.len();
    let wake_fd = stop.wake_fd();
    all.push(PollFd::new(&wake_fd, PollFlags::IN));
    let sig_idx = stop.sig_fd().map(|sfd| {
        let idx = all.len();
        all.push(PollFd::from_borrowed_fd(sfd, PollFlags::IN));
        idx
    });
    let ts = Timespec::try_from(timeout)?;
    let _ = match poll(&mut all, Some(&ts)) {
        Ok(n) => n,
        Err(rustix::io::Errno::INTR) => 0,
        Err(e) => return Err(std::io::Error::from(e).into()),
    };
    let mut wake_or_sig = !all[wake_idx].revents().is_empty();
    if let Some(si) = sig_idx {
        wake_or_sig |= !all[si].revents().is_empty();
    }
    if wake_or_sig {
        stop.drain();
    }
    Ok(all[..fds.len()].iter().map(|p| p.revents()).collect())
}

/// Mark all currently open file descriptors `>= min_fd` as `FD_CLOEXEC` so supervisor children
/// (Sway, dbus-daemon, helpers, guests, scoped systemd-run) never inherit unrelated host descriptors.
pub fn mark_inherited_fds_cloexec(min_fd: u32) -> Result<()> {
    const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
    let rc = unsafe {
        libc::syscall(libc::SYS_close_range, min_fd as libc::c_uint, libc::c_uint::MAX, CLOSE_RANGE_CLOEXEC)
    };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if !matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL | libc::EPERM)) {
        return Err(err).context("close_range(CLOSE_RANGE_CLOEXEC) failed");
    }
    let mut fds = Vec::new();
    for entry in fs::read_dir("/proc/self/fd").context("read /proc/self/fd for CLOEXEC sweep")? {
        let entry = entry?;
        if let Some(fd_num) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) {
            if fd_num >= min_fd && fd_num <= i32::MAX as u32 {
                fds.push(fd_num as i32);
            }
        }
    }
    for raw in fds {
        let fl = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        if fl < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EBADF) {
                continue;
            }
            return Err(e).with_context(|| format!("fcntl(F_GETFD) on fd {raw}"));
        }
        if (fl & libc::FD_CLOEXEC) == 0
            && unsafe { libc::fcntl(raw, libc::F_SETFD, fl | libc::FD_CLOEXEC) } < 0
        {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EBADF) {
                continue;
            }
            return Err(e).with_context(|| format!("fcntl(F_SETFD, FD_CLOEXEC) on fd {raw}"));
        }
    }
    Ok(())
}

/// Watches a lifetime pipe/socket FD via `poll()` without mutating `O_NONBLOCK` or reading bytes,
/// triggering `stop.record_eof()` on EOF/HUP/ERR/readable bytes.
pub struct EofMonitor {
    stop_fd: OwnedFd,
    handle: Option<JoinHandle<()>>,
}

impl EofMonitor {
    pub fn spawn(watch_fd: OwnedFd, stop: StopControl) -> Result<Self> {
        set_cloexec(watch_fd.as_fd(), true)?;
        let stop_fd = eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)
            .map_err(std::io::Error::from)
            .context("create eof monitor stop eventfd")?;
        let stop_fd_thread = rustix::io::fcntl_dupfd_cloexec(&stop_fd, 0).map_err(std::io::Error::from)?;
        let handle = thread::Builder::new()
            .name("kmscua-eof".into())
            .spawn(move || {
                let events = PollFlags::IN
                    | PollFlags::PRI
                    | PollFlags::HUP
                    | PollFlags::ERR
                    | PollFlags::NVAL
                    | PollFlags::RDHUP;
                loop {
                    let mut pfds =
                        [PollFd::new(&stop_fd_thread, PollFlags::IN), PollFd::new(&watch_fd, events)];
                    match poll(&mut pfds, None) {
                        Ok(_) => {}
                        Err(rustix::io::Errno::INTR) => continue,
                        Err(_) => {
                            stop.record_eof();
                            return;
                        }
                    }
                    if !pfds[0].revents().is_empty() {
                        return;
                    }
                    if !pfds[1].revents().is_empty() {
                        stop.record_eof();
                        return;
                    }
                }
            })
            .context("spawn eof monitor thread")?;
        Ok(Self { stop_fd, handle: Some(handle) })
    }

    pub fn close(&mut self) {
        wake_eventfd(self.stop_fd.as_fd());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for EofMonitor {
    fn drop(&mut self) {
        self.close();
    }
}

/// Configure async-signal-safe `pre_exec` hook: restores signal mask, optional `setsid()`,
/// and optional `(src_fd, dst_fd)` duplication clearing `FD_CLOEXEC` on `dst_fd`.
/// Performs ZERO heap allocations, mutex locks, logging, or environment edits.
pub fn configure_child_pre_exec(
    cmd: &mut Command,
    saved_mask: Option<libc::sigset_t>,
    new_session: bool,
    dup_map: Option<(i32, i32)>,
) {
    // SAFETY: Only calls async-signal-safe POSIX functions (`sigprocmask`, `setsid`, `dup2`, `fcntl`).
    unsafe {
        cmd.pre_exec(move || {
            if let Some(ref mask) = saved_mask {
                if libc::sigprocmask(libc::SIG_SETMASK, mask, std::ptr::null_mut()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if new_session && libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if let Some((src, dst)) = dup_map {
                if src == dst {
                    let fl = libc::fcntl(dst, libc::F_GETFD);
                    if fl < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::fcntl(dst, libc::F_SETFD, fl & !libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else if libc::dup2(src, dst) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupState {
    Live,
    Zombie,
    Reaped,
    Lost,
}

/// Process-group leader observed exclusively via `waitid(P_PID, WEXITED | WNOHANG | WNOWAIT)` until `reap()`.
pub struct ManagedGroup {
    pid: i32,
    pub reaped_code: Option<i32>,
    pub zombie_code: Option<i32>,
    pub lost_ownership: bool,
}

impl ManagedGroup {
    pub fn from_pid(pid: i32) -> Self {
        Self { pid, reaped_code: None, zombie_code: None, lost_ownership: false }
    }

    pub fn pid(&self) -> i32 {
        self.pid
    }

    fn waitid_once(&self, flags: libc::c_int) -> std::io::Result<Option<(libc::c_int, libc::c_int)>> {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            let rc = unsafe { libc::waitid(libc::P_PID, self.pid as libc::id_t, &mut info, flags) };
            if rc == 0 {
                let si_pid = unsafe { info.si_pid() };
                if si_pid == 0 {
                    return Ok(None);
                }
                let si_code = info.si_code;
                let si_status = unsafe { info.si_status() };
                return Ok(Some((si_code, si_status)));
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    pub fn probe_ownership(&mut self) -> GroupState {
        if self.reaped_code.is_some() {
            return GroupState::Reaped;
        }
        if self.lost_ownership {
            return GroupState::Lost;
        }
        match self.waitid_once(libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) {
            Ok(None) => GroupState::Live,
            Ok(Some((si_code, si_status))) => {
                self.zombie_code =
                    Some(if si_code == libc::CLD_EXITED { si_status } else { 128 + si_status });
                GroupState::Zombie
            }
            Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
                self.lost_ownership = true;
                GroupState::Lost
            }
            Err(_) => GroupState::Live,
        }
    }

    pub fn exited_status(&mut self) -> Option<i32> {
        if let Some(rc) = self.reaped_code {
            return Some(rc);
        }
        match self.probe_ownership() {
            GroupState::Live => None,
            GroupState::Zombie => Some(self.zombie_code.unwrap_or(1)),
            GroupState::Reaped => self.reaped_code,
            GroupState::Lost => Some(1),
        }
    }

    pub fn reap(&mut self, timeout: Duration) -> Option<i32> {
        if let Some(rc) = self.reaped_code {
            return Some(rc);
        }
        if self.lost_ownership {
            return None;
        }
        let end = Instant::now() + timeout.max(Duration::from_millis(50));
        loop {
            match self.waitid_once(libc::WEXITED | libc::WNOHANG) {
                Ok(Some((si_code, si_status))) => {
                    let rc = if si_code == libc::CLD_EXITED { si_status } else { 128 + si_status };
                    self.reaped_code = Some(rc);
                    return Some(rc);
                }
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
                    self.lost_ownership = true;
                    return None;
                }
                Ok(None) | Err(_) => {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return None;
                    }
                    thread::sleep(left.min(Duration::from_millis(20)).max(Duration::from_millis(5)));
                }
            }
        }
    }
}

pub fn stop_managed_groups(groups: &mut [&mut ManagedGroup], grace: Duration, deadline: Instant) -> bool {
    if groups.is_empty() {
        return true;
    }
    let now = Instant::now();
    let term_dl = (now + grace).min(deadline);
    let mut ok = true;
    let mut active_indices = Vec::new();
    for (idx, g) in groups.iter_mut().enumerate() {
        match g.probe_ownership() {
            GroupState::Lost => {
                ok = false;
                diag(&format!(
                    "private desktop: lost child ownership for group {}; skipping signal",
                    g.pid()
                ));
            }
            GroupState::Reaped => {}
            GroupState::Live | GroupState::Zombie => {
                unsafe {
                    libc::killpg(g.pid(), libc::SIGTERM);
                }
                active_indices.push(idx);
            }
        }
    }
    while !active_indices.is_empty() && Instant::now() < term_dl {
        let mut any_live = false;
        for &idx in &active_indices {
            match groups[idx].probe_ownership() {
                GroupState::Lost => ok = false,
                GroupState::Live => any_live = true,
                GroupState::Zombie | GroupState::Reaped => {}
            }
        }
        if !any_live {
            break;
        }
        let left = term_dl.saturating_duration_since(Instant::now());
        thread::sleep(left.min(Duration::from_millis(20)).max(Duration::from_millis(5)));
    }
    for &idx in &active_indices {
        match groups[idx].probe_ownership() {
            GroupState::Lost => ok = false,
            GroupState::Reaped => {}
            GroupState::Live | GroupState::Zombie => unsafe {
                libc::killpg(groups[idx].pid(), libc::SIGKILL);
            },
        }
    }
    for &idx in &active_indices {
        let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(50));
        if groups[idx].lost_ownership || groups[idx].reap(left).is_none() {
            ok = false;
        }
    }
    ok
}

pub trait PidfdBackend: Send + Sync {
    fn pidfd_open(&self, pid: i32) -> std::io::Result<OwnedFd>;
    fn pidfd_send_signal(&self, pfd: BorrowedFd<'_>, sig: i32) -> std::io::Result<()>;
    fn pidfd_poll_revents(&self, pfd: BorrowedFd<'_>) -> std::io::Result<PollFlags>;
}

pub struct RealPidfd;

impl PidfdBackend for RealPidfd {
    fn pidfd_open(&self, pid: i32) -> std::io::Result<OwnedFd> {
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
        let _ = set_cloexec(fd.as_fd(), true);
        Ok(fd)
    }

    fn pidfd_send_signal(&self, pfd: BorrowedFd<'_>, sig: i32) -> std::io::Result<()> {
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pfd.as_raw_fd(),
                sig,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn pidfd_poll_revents(&self, pfd: BorrowedFd<'_>) -> std::io::Result<PollFlags> {
        let mut fds = [PollFd::new(&pfd, PollFlags::IN)];
        let zero = Timespec { tv_sec: 0, tv_nsec: 0 };
        match poll(&mut fds, Some(&zero)) {
            Ok(_) => Ok(fds[0].revents()),
            Err(e) => Err(std::io::Error::from(e)),
        }
    }
}

pub struct SysEnv {
    pub proc_root: PathBuf,
    pub cgroup_root: PathBuf,
    pub uid: Option<u32>,
    pub pidfd: Option<Arc<dyn PidfdBackend>>,
    pub is_real_proc: bool,
}

impl Default for SysEnv {
    fn default() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            uid: None,
            pidfd: Some(Arc::new(RealPidfd)),
            is_real_proc: true,
        }
    }
}

impl SysEnv {
    pub fn eff_uid(&self) -> u32 {
        self.uid.unwrap_or_else(current_uid)
    }
}

pub fn read_bounded(path: &Path, limit: usize, strict: bool) -> Result<Option<Vec<u8>>, ProcInspectError> {
    let fd = match open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::SRCH) => return Ok(None),
        Err(e) if !strict => {
            let _ = e;
            return Ok(None);
        }
        Err(e) => {
            return Err(ProcInspectError(format!(
                "cannot open {}: {}",
                path.display(),
                std::io::Error::from(e)
            )))
        }
    };
    let mut out = Vec::new();
    let mut chunk = [0u8; 65536];
    while out.len() <= limit {
        let want = (limit + 1 - out.len()).min(chunk.len());
        let n = unsafe { libc::read(fd.as_raw_fd(), chunk.as_mut_ptr().cast(), want) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            if matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) || !strict {
                return Ok(None);
            }
            return Err(ProcInspectError(format!("cannot read {}: {err}", path.display())));
        }
        if n == 0 {
            return Ok(Some(out));
        }
        out.extend_from_slice(&chunk[..n as usize]);
    }
    if strict {
        Err(ProcInspectError(format!("oversized procfs file {}", path.display())))
    } else {
        Ok(None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatInfo {
    pub state: u8,
    pub pgrp: i32,
    pub sid: i32,
    pub starttime: u64,
    pub starttime_raw: Vec<u8>,
}

pub fn parse_stat(stat_bytes: &[u8]) -> Option<StatInfo> {
    let idx = stat_bytes.iter().rposition(|&b| b == b')')?;
    let fields: Vec<&[u8]> =
        stat_bytes[idx + 1..].split(|b| b.is_ascii_whitespace()).filter(|s| !s.is_empty()).collect();
    if fields.len() <= 19 || fields[0].len() != 1 {
        return None;
    }
    let state = fields[0][0];
    let pgrp: i32 = std::str::from_utf8(fields[2]).ok()?.parse().ok()?;
    let sid: i32 = std::str::from_utf8(fields[3]).ok()?.parse().ok()?;
    let ticks = fields[19];
    if ticks.is_empty() || !ticks.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let starttime: u64 = std::str::from_utf8(ticks).ok()?.parse().ok()?;
    Some(StatInfo { state, pgrp, sid, starttime, starttime_raw: ticks.to_vec() })
}

pub fn read_unified_cgroup(pid: Option<i32>, sys: &SysEnv) -> Result<String> {
    let label = match pid {
        Some(p) => p.to_string(),
        None => "self".to_owned(),
    };
    let raw = read_bounded(&sys.proc_root.join(&label).join("cgroup"), 16384, false)
        .ok()
        .flatten()
        .with_context(|| format!("cannot read /proc/{label}/cgroup"))?;
    let text = String::from_utf8_lossy(&raw);
    let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
    ensure!(lines.len() == 1 && lines[0].starts_with("0::"), "unified cgroup v2 hierarchy is required");
    let rel = lines[0][3..].trim();
    ensure!(
        rel.starts_with('/') && !Path::new(rel).components().any(|c| matches!(c, Component::ParentDir)),
        "invalid unified cgroup path: {rel:?}"
    );
    Ok(rel.to_owned())
}

pub fn normalize_scope_prefix(scope_spec: &str) -> Result<Vec<String>> {
    ensure!(
        scope_spec.starts_with('/')
            && !Path::new(scope_spec).components().any(|c| matches!(c, Component::ParentDir)),
        "invalid verified scope path: {scope_spec:?}"
    );
    let parts: Vec<String> = Path::new(scope_spec)
        .components()
        .filter_map(|c| match c {
            Component::RootDir => Some("/".to_owned()),
            Component::Normal(p) => Some(p.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    ensure!(parts.len() >= 2, "invalid verified scope path: {scope_spec:?}");
    Ok(parts)
}

pub fn cgroup_within_scope(cg_parts: &[String], scope_parts: &[String]) -> bool {
    cg_parts.len() >= scope_parts.len() && cg_parts[..scope_parts.len()] == *scope_parts
}

pub fn require_working_pidfd(sys: &SysEnv) -> Result<()> {
    let pidfd_ops =
        sys.pidfd.as_ref().context("lazy private desktop requires Linux pidfd_open and pidfd_send_signal")?;
    let self_stat = read_bounded(&sys.proc_root.join("self/stat"), 16384, false)
        .ok()
        .flatten()
        .and_then(|b| parse_stat(&b));
    ensure!(
        self_stat.is_some(),
        "lazy private desktop requires readable procfs stat under {}",
        sys.proc_root.display()
    );
    let my_pid = std::process::id() as i32;
    let fd = pidfd_ops.pidfd_open(my_pid).context("lazy private desktop requires working pidfd_open")?;
    pidfd_ops
        .pidfd_send_signal(fd.as_fd(), 0)
        .context("lazy private desktop requires working pidfd_send_signal")?;
    Ok(())
}

pub fn stream_environ_has_markers(
    env_path: &Path,
    want_id: &[u8],
    want_rt: &[u8],
) -> Result<Option<bool>, ProcInspectError> {
    const MAX_STREAM_BYTES: usize = 64 << 20;
    const MAX_ENTRY_BYTES: usize = 4 << 20;
    let fd = match open(env_path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::SRCH) => return Ok(None),
        Err(e) => {
            return Err(ProcInspectError(format!(
                "cannot open {}: {}",
                env_path.display(),
                std::io::Error::from(e)
            )))
        }
    };
    let mut found_id = false;
    let mut found_rt = false;
    let mut oversized = false;
    let mut total = 0usize;
    let mut carry = Vec::new();
    let cap = (want_id.len() + 1).max(want_rt.len() + 1).max(MAX_ENTRY_BYTES);
    let mut chunk = [0u8; 65536];
    loop {
        let n = unsafe { libc::read(fd.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len()) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            if matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) {
                return Ok(None);
            }
            return Err(ProcInspectError(format!("cannot read {}: {err}", env_path.display())));
        }
        if n == 0 {
            if !carry.is_empty() && !oversized {
                found_id |= carry.as_slice() == want_id;
                found_rt |= carry.as_slice() == want_rt;
            }
            return Ok(Some(found_id && found_rt));
        }
        let slice = &chunk[..n as usize];
        total += slice.len();
        if total > MAX_STREAM_BYTES {
            return Err(ProcInspectError(format!(
                "environ stream exceeded {MAX_STREAM_BYTES} bytes: {}",
                env_path.display()
            )));
        }
        let mut parts = slice.split(|&b| b == 0).peekable();
        while let Some(piece) = parts.next() {
            let is_last = parts.peek().is_none();
            if !oversized {
                if carry.len() + piece.len() > cap {
                    carry.clear();
                    oversized = true;
                } else {
                    carry.extend_from_slice(piece);
                }
            }
            if !is_last {
                if !oversized {
                    found_id |= carry.as_slice() == want_id;
                    found_rt |= carry.as_slice() == want_rt;
                    if found_id && found_rt {
                        return Ok(Some(true));
                    }
                }
                carry.clear();
                oversized = false;
            }
        }
    }
}

pub fn pidfd_poll_exited(pfd: BorrowedFd<'_>, sys: &SysEnv) -> Result<bool, String> {
    let Some(ops) = sys.pidfd.as_ref() else {
        return Err("pidfd unavailable".into());
    };
    let rev = ops.pidfd_poll_revents(pfd).map_err(|e| format!("pidfd poll failed: {e}"))?;
    let bad = PollFlags::ERR | PollFlags::NVAL;
    if rev.intersects(bad) {
        return Err(format!("pidfd poll error event 0x{:x}", rev.bits()));
    }
    if rev.contains(PollFlags::IN) {
        return Ok(true);
    }
    if rev.contains(PollFlags::HUP) {
        return Err("indeterminate bare POLLHUP on pidfd without POLLIN".into());
    }
    Ok(false)
}

fn verify_pid_incarnation(
    pid: i32,
    ticks: &[u8],
    uid: u32,
    sys: &SysEnv,
    strict: bool,
) -> Result<Option<bool>, ProcInspectError> {
    let pdir = sys.proc_root.join(pid.to_string());
    let st = match fs::metadata(&pdir) {
        Ok(s) => s,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => return Ok(None),
        Err(e) if !strict => {
            let _ = e;
            return Ok(None);
        }
        Err(e) => return Err(ProcInspectError(format!("cannot stat {}: {e}", pdir.display()))),
    };
    if st.uid() != uid {
        return Ok(Some(false));
    }
    let Some(raw) = read_bounded(&pdir.join("stat"), 16384, strict)? else {
        return Ok(None);
    };
    let Some(parsed) = parse_stat(&raw) else {
        if strict {
            return Err(ProcInspectError(format!("malformed stat for {}", pdir.display())));
        }
        return Ok(Some(false));
    };
    Ok(Some(parsed.starttime_raw == ticks))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZombieClass {
    Dead,
    LiveSiblings,
    Unknown,
}

/// Classify a `Z`/`X`/`x` task via kernel `pidfd` exit readiness (Linux 5.15 Tegra fix).
pub fn classify_zombie_thread_group(
    pid: i32,
    ticks: &[u8],
    uid: u32,
    sys: &SysEnv,
    strict: bool,
) -> Result<ZombieClass, ProcInspectError> {
    let Some(ops) = sys.pidfd.as_ref() else {
        return Ok(ZombieClass::Unknown);
    };
    let pfd = match ops.pidfd_open(pid) {
        Ok(fd) => fd,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ESRCH | libc::ENOENT)) => {
            return Ok(ZombieClass::Dead);
        }
        Err(_) => return Ok(ZombieClass::Unknown),
    };
    let inc = verify_pid_incarnation(pid, ticks, uid, sys, strict)?;
    if inc != Some(true) {
        return Ok(ZombieClass::Dead);
    }
    match pidfd_poll_exited(pfd.as_fd(), sys) {
        Ok(true) => Ok(ZombieClass::Dead),
        Ok(false) => Ok(ZombieClass::LiveSiblings),
        Err(_) => Ok(ZombieClass::Unknown),
    }
}

fn read_cgroup_parts(pdir: &Path, strict: bool) -> Result<(Option<Vec<String>>, bool), ProcInspectError> {
    let Some(raw) = read_bounded(&pdir.join("cgroup"), 16384, strict)? else {
        return Ok((None, true));
    };
    let text = String::from_utf8_lossy(&raw);
    let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
    if lines.len() != 1 || !lines[0].starts_with("0::") {
        if strict {
            return Err(ProcInspectError(format!("invalid cgroup for {}", pdir.display())));
        }
        return Ok((None, false));
    }
    let rel = lines[0][3..].trim();
    if !rel.starts_with('/') || Path::new(rel).components().any(|c| matches!(c, Component::ParentDir)) {
        if strict {
            return Err(ProcInspectError(format!("invalid cgroup for {}", pdir.display())));
        }
        return Ok((None, false));
    }
    let parts = Path::new(rel)
        .components()
        .filter_map(|c| match c {
            Component::RootDir => Some("/".to_owned()),
            Component::Normal(p) => Some(p.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    Ok((Some(parts), false))
}

#[allow(clippy::too_many_arguments)]
pub fn match_session_orphan(
    pid: i32,
    uid: u32,
    want_id: &[u8],
    want_rt: &[u8],
    exclude_pgids: Option<&HashSet<i32>>,
    min_starttime: Option<u64>,
    scope_parts: Option<&[String]>,
    sys: &SysEnv,
    strict: bool,
) -> Result<Option<Vec<u8>>, ProcInspectError> {
    let pdir = sys.proc_root.join(pid.to_string());
    let st = match fs::metadata(&pdir) {
        Ok(s) => s,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) || !strict => {
            return Ok(None);
        }
        Err(e) => return Err(ProcInspectError(format!("cannot stat {}: {e}", pdir.display()))),
    };
    if st.uid() != uid {
        return Ok(None);
    }
    let Some(raw_stat) = read_bounded(&pdir.join("stat"), 16384, strict)? else {
        return Ok(None);
    };
    let Some(parsed) = parse_stat(&raw_stat) else {
        if strict {
            return Err(ProcInspectError(format!("malformed stat for {}", pdir.display())));
        }
        return Ok(None);
    };
    if exclude_pgids.is_some_and(|ex| ex.contains(&parsed.pgrp))
        || min_starttime.is_some_and(|min| parsed.starttime < min)
    {
        return Ok(None);
    }

    let zombie_state = if matches!(parsed.state, b'Z' | b'X' | b'x') {
        Some(classify_zombie_thread_group(pid, &parsed.starttime_raw, uid, sys, strict)?)
    } else {
        None
    };
    if zombie_state == Some(ZombieClass::Dead) {
        return Ok(None);
    }

    let mut cg_parts = None;
    if let Some(sp) = scope_parts {
        let (parts, vanished) = read_cgroup_parts(&pdir, strict)?;
        if vanished {
            return Ok(None);
        }
        if let Some(ref p) = parts {
            if cgroup_within_scope(p, sp) {
                return Ok(Some(parsed.starttime_raw));
            }
        }
        cg_parts = parts;
    }

    if zombie_state == Some(ZombieClass::LiveSiblings) {
        if cg_parts.is_some() {
            return Ok(None);
        }
        if strict {
            return Err(ProcInspectError(format!("zombie leader {pid} still has live sibling threads")));
        }
        return Ok(None);
    }

    match stream_environ_has_markers(&pdir.join("environ"), want_id, want_rt) {
        Ok(Some(true)) => Ok(Some(parsed.starttime_raw)),
        Ok(_) => Ok(None),
        Err(e) => {
            if cg_parts.is_some() {
                Ok(None)
            } else if strict {
                Err(e)
            } else {
                Ok(None)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_with_errors(
    app_id: &str,
    runtime: &Path,
    exclude_pids: &HashSet<i32>,
    exclude_pgids: Option<&HashSet<i32>>,
    min_starttime: Option<u64>,
    scope_parts: Option<&[String]>,
    sys: &SysEnv,
    strict_proc: bool,
) -> Result<(HashMap<i32, Vec<u8>>, Vec<String>)> {
    let my_uid = sys.eff_uid();
    let my_pid = std::process::id() as i32;
    let want_id = format!("KMSCUA_APP_ID={app_id}").into_bytes();
    let mut want_rt = b"XDG_RUNTIME_DIR=".to_vec();
    want_rt.extend_from_slice(runtime.as_os_str().as_bytes());
    let mut found = HashMap::new();
    let mut errors = Vec::new();

    let entries = match fs::read_dir(&sys.proc_root) {
        Ok(it) => it,
        Err(e) if strict_proc => return Err(e.into()),
        Err(_) => return Ok((found, errors)),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = s.parse::<i32>() else { continue };
        if pid == my_pid || exclude_pids.contains(&pid) {
            continue;
        }
        match match_session_orphan(
            pid,
            my_uid,
            &want_id,
            &want_rt,
            exclude_pgids,
            min_starttime,
            scope_parts,
            sys,
            strict_proc,
        ) {
            Ok(Some(ticks)) => {
                found.insert(pid, ticks);
            }
            Ok(None) => {}
            Err(e) => errors.push(e.0),
        }
    }
    Ok((found, errors))
}

#[allow(clippy::too_many_arguments)]
pub fn scan_session_orphans(
    app_id: &str,
    runtime: &Path,
    exclude_pids: &HashSet<i32>,
    exclude_pgids: Option<&HashSet<i32>>,
    min_starttime: Option<u64>,
    scope_unit: Option<&str>,
    sys: &SysEnv,
    strict_proc: bool,
) -> Result<HashMap<i32, Vec<u8>>> {
    let scope_parts = scope_unit.map(normalize_scope_prefix).transpose()?;
    let (found, errors) = scan_with_errors(
        app_id,
        runtime,
        exclude_pids,
        exclude_pgids,
        min_starttime,
        scope_parts.as_deref(),
        sys,
        strict_proc,
    )?;
    if strict_proc && !errors.is_empty() {
        bail!("{}", errors.iter().take(3).cloned().collect::<Vec<_>>().join("; "));
    }
    Ok(found)
}

#[allow(clippy::too_many_arguments)]
pub fn sweep_session_orphans(
    app_id: &str,
    runtime: &Path,
    exclude_pids: &HashSet<i32>,
    exclude_pgids: Option<&HashSet<i32>>,
    min_starttime: Option<u64>,
    scope_unit: Option<&str>,
    grace: Duration,
    deadline: Instant,
    sys: &SysEnv,
    require_pidfd: bool,
) -> bool {
    let scope_parts = match scope_unit.map(normalize_scope_prefix).transpose() {
        Ok(p) => p,
        Err(e) => {
            diag(&format!("private desktop: invalid scope unit for sweep: {e}"));
            return false;
        }
    };
    let Some(ops) = sys.pidfd.as_ref() else {
        diag(if require_pidfd {
            "private desktop: pidfd unavailable; failing teardown"
        } else {
            "private desktop: pidfd unavailable; skipping sweep"
        });
        return !require_pidfd;
    };
    let my_uid = sys.eff_uid();
    let mut scan_errors: Vec<String> = Vec::new();
    let mut warned = false;
    let mut signal_failed = false;
    let mut pinned: HashMap<(i32, Vec<u8>), OwnedFd> = HashMap::new();
    let mut termed: HashSet<(i32, Vec<u8>)> = HashSet::new();
    let mut exited: HashSet<(i32, Vec<u8>)> = HashSet::new();
    let now = Instant::now();
    let total_left = deadline.saturating_duration_since(now);
    let kill_reserve = (total_left / 4).max(Duration::from_millis(50)).min(Duration::from_millis(250));
    let term_dl = (now + grace).min(deadline.checked_sub(kill_reserve).unwrap_or(now).max(now));

    let mut note_err = |msg: String| {
        if !warned {
            warned = true;
            diag(&msg);
        }
        if require_pidfd {
            signal_failed = true;
        }
    };

    let mut last_remaining: HashMap<i32, Vec<u8>> = HashMap::new();
    for sig in [libc::SIGTERM, libc::SIGKILL] {
        let phase_dl = if sig == libc::SIGTERM {
            term_dl
        } else {
            deadline.min(Instant::now() + Duration::from_millis(450))
        };
        let mut empty = 0u32;
        loop {
            let mut known = exclude_pids.clone();
            for (pid_k, ticks_k) in pinned.keys().chain(exited.iter()) {
                match verify_pid_incarnation(*pid_k, ticks_k, my_uid, sys, require_pidfd) {
                    Ok(Some(true)) => {
                        known.insert(*pid_k);
                    }
                    Ok(_) => {}
                    Err(e) => scan_errors.push(e.0),
                }
            }
            let remaining = match scan_with_errors(
                app_id,
                runtime,
                &known,
                exclude_pgids,
                min_starttime,
                scope_parts.as_deref(),
                sys,
                require_pidfd,
            ) {
                Ok((raw, errs)) => {
                    scan_errors.extend(errs);
                    raw.into_iter()
                        .filter(|(p, t)| !exited.contains(&(*p, t.clone())))
                        .collect::<HashMap<_, _>>()
                }
                Err(e) => {
                    scan_errors.push(format!("{e:#}"));
                    HashMap::new()
                }
            };

            for (&pid, ticks) in &remaining {
                let key = (pid, ticks.clone());
                if sig == libc::SIGTERM && termed.contains(&key) {
                    continue;
                }
                if !pinned.contains_key(&key) && !exited.contains(&key) {
                    match ops.pidfd_open(pid) {
                        Ok(fd) => {
                            let _ = set_cloexec(fd.as_fd(), true);
                            match verify_pid_incarnation(pid, ticks, my_uid, sys, require_pidfd) {
                                Ok(Some(true)) => {
                                    if sys.is_real_proc {
                                        match pidfd_poll_exited(fd.as_fd(), sys) {
                                            Ok(true) => {
                                                exited.insert(key.clone());
                                                continue;
                                            }
                                            Ok(false) => {}
                                            Err(e) => {
                                                note_err(format!("private desktop: pidfd poll warning: {e}"))
                                            }
                                        }
                                    }
                                    pinned.insert(key.clone(), fd);
                                }
                                Ok(_) => continue,
                                Err(e) => {
                                    note_err(format!("private desktop: pidfd verify warning: {e}"));
                                    continue;
                                }
                            }
                        }
                        Err(e) if matches!(e.raw_os_error(), Some(libc::ESRCH | libc::ENOENT)) => continue,
                        Err(e)
                            if sig == libc::SIGTERM
                                && !require_pidfd
                                && e.raw_os_error() == Some(libc::ENOSYS) =>
                        {
                            return true;
                        }
                        Err(e) => {
                            note_err(format!("private desktop: pidfd open warning: {e}"));
                            continue;
                        }
                    }
                }
                if sig == libc::SIGTERM {
                    if let Some(pfd) = pinned.get(&key) {
                        match ops.pidfd_send_signal(pfd.as_fd(), libc::SIGTERM) {
                            Ok(()) => {
                                termed.insert(key);
                            }
                            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {
                                exited.insert(key.clone());
                                pinned.remove(&key);
                            }
                            Err(e) => note_err(format!("private desktop: pidfd signal warning: {e}")),
                        }
                    }
                }
            }

            if sig == libc::SIGKILL {
                let keys: Vec<_> = pinned.keys().cloned().collect();
                for key in keys {
                    if let Some(pfd) = pinned.get(&key) {
                        match ops.pidfd_send_signal(pfd.as_fd(), libc::SIGKILL) {
                            Ok(()) => {}
                            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {
                                exited.insert(key.clone());
                                pinned.remove(&key);
                            }
                            Err(e) => note_err(format!("private desktop: pidfd kill warning: {e}")),
                        }
                    }
                }
            }

            // Prune exited pinned pidfds.
            let keys: Vec<_> = pinned.keys().cloned().collect();
            for key in keys {
                let done = if let Some(pfd) = pinned.get(&key) {
                    match pidfd_poll_exited(pfd.as_fd(), sys) {
                        Ok(d) => d,
                        Err(e) => {
                            note_err(format!("private desktop: pidfd poll warning: {e}"));
                            false
                        }
                    }
                } else {
                    false
                };
                if done {
                    exited.insert(key.clone());
                    pinned.remove(&key);
                }
            }

            last_remaining = remaining;
            if last_remaining.is_empty() && pinned.is_empty() {
                empty += 1;
                if empty >= 2 {
                    if require_pidfd && (!scan_errors.is_empty() || signal_failed) {
                        if let Some(first) = scan_errors.first() {
                            diag(&format!("private desktop: orphan inspection failed: {first}"));
                        }
                        return false;
                    }
                    return true;
                }
            } else {
                empty = 0;
            }
            if Instant::now() >= phase_dl {
                break;
            }
            let step = if last_remaining.is_empty() && pinned.is_empty() {
                Duration::from_millis(30)
            } else {
                Duration::from_millis(60)
            };
            let left = phase_dl.saturating_duration_since(Instant::now());
            thread::sleep(left.min(step).max(Duration::from_millis(5)));
        }
    }

    let live_left = pinned.len();
    pinned.clear();
    if !last_remaining.is_empty() || live_left > 0 {
        diag(&format!(
            "private desktop: {} detached process(es) survived teardown",
            last_remaining.len().max(live_left)
        ));
        return false;
    }
    if require_pidfd && (!scan_errors.is_empty() || signal_failed) {
        if let Some(first) = scan_errors.first() {
            diag(&format!("private desktop: orphan inspection failed: {first}"));
        }
        return false;
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegProbe {
    Alive,
    Exited,
    Indeterminate,
}

/// Tracks `pidfd`s for `cua private run` peers verified before `exec`.
pub struct RegisteredRuns {
    entries: Vec<(OwnedFd, i32, Vec<u8>)>,
}

impl Default for RegisteredRuns {
    fn default() -> Self {
        Self::new()
    }
}

impl RegisteredRuns {
    pub fn new() -> Self {
        Self { entries: Vec::new() }
    }

    fn probe(pfd: BorrowedFd<'_>, pid: i32, ticks: &[u8], sys: &SysEnv) -> RegProbe {
        match pidfd_poll_exited(pfd, sys) {
            Err(_) => RegProbe::Indeterminate,
            Ok(true) => RegProbe::Exited,
            Ok(false) => {
                let raw = read_bounded(&sys.proc_root.join(pid.to_string()).join("stat"), 16384, false)
                    .ok()
                    .flatten();
                match raw.and_then(|b| parse_stat(&b)) {
                    Some(parsed) if parsed.starttime_raw == ticks => RegProbe::Alive,
                    _ => RegProbe::Indeterminate,
                }
            }
        }
    }

    fn check_scope(pid: i32, scope_unit: &str, sys: &SysEnv) -> Result<()> {
        let rel = read_unified_cgroup(Some(pid), sys)?;
        let ok = if scope_unit.starts_with('/') {
            let cg_parts = normalize_scope_prefix(&rel)?;
            let scope_parts = normalize_scope_prefix(scope_unit)?;
            cgroup_within_scope(&cg_parts, &scope_parts)
        } else {
            Path::new(&rel).file_name().and_then(|n| n.to_str()) == Some(scope_unit)
        };
        let cg_dir = sys.cgroup_root.join(rel.trim_start_matches('/'));
        ensure!(ok && cg_dir.is_dir(), "launch registration peer is not inside scope {scope_unit}");
        Ok(())
    }

    pub fn close_all(&mut self) {
        self.entries.clear();
    }

    pub fn register(
        &mut self,
        client: &UnixStream,
        scope_unit: Option<&str>,
        stop: &StopControl,
        sys: &SysEnv,
    ) -> Result<()> {
        stop.check_live()?;
        let uid = sys.eff_uid();
        let (peer_pid, peer_uid, _) = peer_cred(client.as_fd())?;
        ensure!(
            peer_uid == uid && peer_pid > 0 && peer_pid != std::process::id() as i32,
            "invalid peer credentials for launch registration"
        );
        let mut pfd: Option<OwnedFd> = None;
        if sys.is_real_proc {
            let mut raw_fd: libc::c_int = -1;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    client.as_raw_fd(),
                    libc::SOL_SOCKET,
                    SO_PEERPIDFD,
                    (&mut raw_fd as *mut libc::c_int).cast(),
                    &mut len,
                )
            };
            if rc == 0 && len as usize == std::mem::size_of::<libc::c_int>() && raw_fd >= 0 {
                let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                let _ = set_cloexec(fd.as_fd(), true);
                pfd = Some(fd);
            } else if rc != 0 {
                let err = std::io::Error::last_os_error();
                if !matches!(
                    err.raw_os_error(),
                    Some(libc::ENOPROTOOPT | libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
                ) {
                    return Err(err).context("SO_PEERPIDFD failed");
                }
            }
        }
        let pfd = match pfd {
            Some(fd) => fd,
            None => {
                let ops = sys.pidfd.as_ref().context("pidfd_open unavailable for launch registration")?;
                let fd = ops.pidfd_open(peer_pid).context("pidfd_open peer failed")?;
                let _ = set_cloexec(fd.as_fd(), true);
                fd
            }
        };

        let pmeta = fs::metadata(sys.proc_root.join(peer_pid.to_string()))?;
        ensure!(pmeta.uid() == uid, "launch registration peer UID mismatch");
        let parsed = read_bounded(&sys.proc_root.join(peer_pid.to_string()).join("stat"), 16384, false)
            .ok()
            .flatten()
            .and_then(|b| parse_stat(&b))
            .context("launch registration peer stat missing")?;
        ensure!(
            !matches!(parsed.state, b'Z' | b'X' | b'x') && parsed.sid > 0,
            "launch registration peer is not an active process"
        );
        let ticks = parsed.starttime_raw;
        ensure!(
            Self::probe(pfd.as_fd(), peer_pid, &ticks, sys) == RegProbe::Alive,
            "launch registration peer exited before handshake"
        );
        if let Some(su) = scope_unit {
            Self::check_scope(peer_pid, su, sys)?;
        }
        stop.check_live()?;

        let nonce = random_hex(16)?;
        let mut challenge = Vec::with_capacity(nonce.len() + 2);
        challenge.push(b'?');
        challenge.extend_from_slice(nonce.as_bytes());
        challenge.push(b'\n');
        sendall_bounded(
            client.as_fd(),
            &challenge,
            Instant::now() + Duration::from_secs(2),
            Some(stop),
            "register-run challenge",
        )?;
        let reply = recv_until_eof_or_limit(
            client.as_fd(),
            Some(128),
            Instant::now() + Duration::from_secs(2),
            Some(stop),
            false,
        )?;
        let mut expected = nonce.into_bytes();
        expected.push(b'\n');
        ensure!(reply == expected, "launch registration live handshake mismatch");
        stop.check_live()?;
        ensure!(
            Self::probe(pfd.as_fd(), peer_pid, &ticks, sys) == RegProbe::Alive,
            "launch registration peer exited during handshake"
        );
        if let Some(su) = scope_unit {
            Self::check_scope(peer_pid, su, sys)?;
        }
        self.entries.retain(|(f, p, t)| Self::probe(f.as_fd(), *p, t, sys) != RegProbe::Exited);
        if self.entries.iter().any(|(_, ep, et)| *ep == peer_pid && *et == ticks) {
            return Ok(());
        }
        self.entries.push((pfd, peer_pid, ticks));
        Ok(())
    }

    pub fn stop_all(&mut self, grace: Duration, deadline: Instant, sys: &SysEnv) -> bool {
        if self.entries.is_empty() {
            return true;
        }
        let Some(ops) = sys.pidfd.as_ref() else {
            return false;
        };
        let now = Instant::now();
        let total = deadline.saturating_duration_since(now);
        let kill_res = (total / 4).max(Duration::from_millis(50)).min(Duration::from_millis(250));
        let term_dl = (now + grace).min(deadline.checked_sub(kill_res).unwrap_or(now).max(now));
        let mut ok = true;
        let mut done: Vec<bool> = vec![false; self.entries.len()];

        for sig in [libc::SIGTERM, libc::SIGKILL] {
            let wait_to = if sig == libc::SIGTERM {
                term_dl
            } else {
                deadline
                    .min(Instant::now() + Duration::from_millis(500))
                    .max(Instant::now() + Duration::from_millis(50))
            };
            for (i, (pfd, pid, ticks)) in self.entries.iter().enumerate() {
                if done[i] {
                    continue;
                }
                match Self::probe(pfd.as_fd(), *pid, ticks, sys) {
                    RegProbe::Exited => {
                        done[i] = true;
                        continue;
                    }
                    RegProbe::Indeterminate => ok = false,
                    RegProbe::Alive => {}
                }
                match ops.pidfd_send_signal(pfd.as_fd(), sig) {
                    Ok(()) => {}
                    Err(e) if e.raw_os_error() == Some(libc::ESRCH) => done[i] = true,
                    Err(_) => ok = false,
                }
            }
            while Instant::now() < wait_to {
                let mut all_done = true;
                for (i, (pfd, pid, ticks)) in self.entries.iter().enumerate() {
                    if done[i] {
                        continue;
                    }
                    match Self::probe(pfd.as_fd(), *pid, ticks, sys) {
                        RegProbe::Exited => done[i] = true,
                        RegProbe::Indeterminate => {
                            ok = false;
                            all_done = false;
                        }
                        RegProbe::Alive => all_done = false,
                    }
                }
                if all_done {
                    break;
                }
                let left = wait_to.saturating_duration_since(Instant::now());
                thread::sleep(left.min(Duration::from_millis(20)).max(Duration::from_millis(5)));
            }
        }

        let mut still = Vec::new();
        for (i, (pfd, pid, ticks)) in self.entries.drain(..).enumerate() {
            let is_done = done[i] || Self::probe(pfd.as_fd(), pid, &ticks, sys) == RegProbe::Exited;
            if !is_done {
                ok = false;
                still.push((pfd, pid, ticks));
            }
        }
        self.entries = still;
        ok
    }
}
