use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use kmscua_desktop::{
    backend::{Endpoint, PrivatePinStatus},
    handedness::Handedness,
    private_desktop::PrivateDesktop,
    Backend,
};
use tokio::sync::OwnedMutexGuard;

use super::child::{
    format_cleanup_error, format_sticky_error, launch_and_open, ChildSession, CleanupOutcome, LaunchOutcome,
    POLL_SLICE,
};
use super::{format_failed_doctor, posix_shell_quote, LazyPrivateConfig};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommittedPinObservation {
    Live,
    Exited(String),
    Replaced,
    Missing,
    Indeterminate(String),
}

pub enum LazyAdmission {
    Ready,
    FailedDiagnostic,
}

#[derive(Clone)]
pub(crate) struct SessionHandle {
    pub(crate) dir: PathBuf,
    pub(crate) dir_str: String,
    pub(crate) exe_str: String,
    pub(crate) desktop: Arc<PrivateDesktop>,
    alive_flag: Arc<AtomicBool>,
    exit_reason: Arc<Mutex<Option<String>>>,
}

impl SessionHandle {
    pub(crate) fn is_alive(&self) -> bool {
        self.alive_flag.load(Ordering::Acquire)
    }

    pub(crate) fn run_argv_prefix(&self) -> [String; 5] {
        [self.exe_str.clone(), "private".into(), "run".into(), self.dir_str.clone(), "--".into()]
    }

    pub(crate) fn control_argv_prefix(&self) -> [String; 4] {
        [self.exe_str.clone(), "private".into(), "control".into(), self.dir_str.clone()]
    }

    pub(crate) fn exit_reason_or(&self, fallback: &str) -> String {
        self.exit_reason.lock().unwrap().clone().unwrap_or_else(|| fallback.to_owned())
    }
}

enum StopCmd {
    RetireFailed(String),
    Shutdown,
}

struct RunningSession {
    handle: SessionHandle,
    stop_tx: mpsc::Sender<StopCmd>,
    monitor: Option<JoinHandle<()>>,
}

/// 4-state lifecycle machine (`Idle | Running | Failed | Closed`).
enum State {
    Idle,
    Running(RunningSession),
    Failed {
        dir: Option<PathBuf>,
        error: String,
        cleanup_error: Option<String>,
        monitor: Option<JoinHandle<()>>,
    },
    Closed {
        cleanup_error: Option<String>,
        monitor: Option<JoinHandle<()>>,
    },
}

struct LazyPrivateInner {
    cfg: LazyPrivateConfig,
    closing: AtomicBool,
    state: Mutex<State>,
    lifecycle: Arc<tokio::sync::Mutex<()>>,
    active_launch_cancel: Mutex<Option<Arc<AtomicBool>>>,
}

impl LazyPrivateInner {
    fn signal_shutdown_locked(&self, st: &mut State, take_monitor: bool) -> Option<JoinHandle<()>> {
        match st {
            State::Running(run) => {
                run.handle.alive_flag.store(false, Ordering::SeqCst);
                let _ = run.stop_tx.send(StopCmd::Shutdown);
                let mut monitor = run.monitor.take();
                let taken = if take_monitor { monitor.take() } else { None };
                *st = State::Closed { cleanup_error: None, monitor };
                taken
            }
            State::Failed { monitor, .. } | State::Closed { monitor, .. } => {
                if take_monitor {
                    monitor.take()
                } else {
                    None
                }
            }
            State::Idle => {
                *st = State::Closed { cleanup_error: None, monitor: None };
                None
            }
        }
    }
}

impl Drop for LazyPrivateInner {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        if let Some(cancel) = self.active_launch_cancel.lock().unwrap().as_ref() {
            cancel.store(true, Ordering::Release);
        }
        let monitor = self.signal_shutdown_locked(&mut self.state.lock().unwrap(), true);
        if let Some(h) = monitor.filter(|h| h.thread().id() != thread::current().id()) {
            let _ = h.join();
        }
    }
}

pub struct LazyPrivateBackend {
    inner: Arc<LazyPrivateInner>,
}

struct LaunchCleanupGuard {
    inner: Arc<LazyPrivateInner>,
    lock: Option<OwnedMutexGuard<()>>,
    cancel: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<LaunchOutcome>>,
    sticky_override: Option<String>,
}

impl LaunchCleanupGuard {
    fn disarm(mut self) -> OwnedMutexGuard<()> {
        *self.inner.active_launch_cancel.lock().unwrap() = None;
        self.task = None;
        self.lock.take().expect("lifecycle lock held")
    }
}

impl Drop for LaunchCleanupGuard {
    fn drop(&mut self) {
        let Some(lock) = self.lock.take() else {
            return;
        };
        self.cancel.store(true, Ordering::Release);
        let (task, inner, sticky) = (self.task.take(), self.inner.clone(), self.sticky_override.take());
        let finalize = async move {
            let _lock = lock;
            if let Some(handle) = task {
                match handle.await {
                    Ok(LaunchOutcome::Ready(mut launched)) => {
                        let label = if sticky.is_some() {
                            "failed lazy desktop cleanup"
                        } else {
                            "cancelled lazy desktop cleanup"
                        };
                        let dir = launched.dir.clone();
                        let out =
                            tokio::task::spawn_blocking(move || launched.child.shutdown_cooperative(label))
                                .await
                                .ok();
                        apply_post_launch_cleanup(&inner, Some(dir), sticky, out);
                    }
                    Ok(LaunchOutcome::CancelledClean) => {
                        apply_post_launch_cleanup(&inner, None, sticky, None)
                    }
                    Ok(LaunchOutcome::Failed { dir, error, cleanup_error }) => {
                        record_launch_failure(&inner, dir, sticky.unwrap_or(error), cleanup_error);
                    }
                    Err(e) => {
                        let msg =
                            sticky.unwrap_or_else(|| format!("lazy private desktop launch task failed: {e}"));
                        record_launch_failure(&inner, None, msg, None);
                    }
                }
            } else if let Some(msg) = sticky {
                record_launch_failure(&inner, None, msg, None);
            }
            *inner.active_launch_cancel.lock().unwrap() = None;
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(finalize);
        } else {
            *self.inner.active_launch_cancel.lock().unwrap() = None;
        }
    }
}

fn record_closed_cleanup_error(st: &mut State, cleanup_error: Option<String>) {
    match st {
        State::Idle => {
            *st = State::Closed { cleanup_error, monitor: None };
        }
        State::Closed { cleanup_error: cur, .. } | State::Failed { cleanup_error: cur, .. } => {
            if cur.is_none() && cleanup_error.is_some() {
                *cur = cleanup_error;
            }
        }
        State::Running(_) => {}
    }
}

fn apply_post_launch_cleanup(
    inner: &LazyPrivateInner,
    dir: Option<PathBuf>,
    sticky: Option<String>,
    out: Option<CleanupOutcome>,
) {
    let (head, tail) = out.map_or((None, String::new()), |o| (o.head, o.stderr_tail));
    let cleanup_error = head.as_deref().map(|h| format_cleanup_error(h, &tail));
    let mut st = inner.state.lock().unwrap();
    if inner.closing.load(Ordering::Acquire) {
        record_closed_cleanup_error(&mut st, cleanup_error);
    } else if let Some(primary) = sticky {
        *st = State::Failed {
            dir,
            error: format_sticky_error(&primary, None, head.as_deref(), &tail, false),
            cleanup_error,
            monitor: None,
        };
    } else if let Some(h) = head {
        *st = State::Failed {
            dir,
            error: format_sticky_error("", None, Some(&h), &tail, false),
            cleanup_error,
            monitor: None,
        };
    }
}

fn record_launch_failure(
    inner: &LazyPrivateInner,
    dir: Option<PathBuf>,
    error: String,
    cleanup_error: Option<String>,
) {
    let mut st = inner.state.lock().unwrap();
    if inner.closing.load(Ordering::Acquire) {
        record_closed_cleanup_error(&mut st, cleanup_error);
    } else if matches!(&*st, State::Idle) {
        *st = State::Failed { dir, error, cleanup_error, monitor: None };
    }
}

fn update_monitor_state(
    weak: &Weak<LazyPrivateInner>,
    dir: &PathBuf,
    primary: &str,
    cleanup_head: Option<&str>,
    tail: &str,
    reconnect: bool,
    force_close: bool,
) {
    let Some(inner) = weak.upgrade() else {
        return;
    };
    let closing = inner.closing.load(Ordering::Acquire) || force_close;
    let cleanup_error = cleanup_head.map(|h| format_cleanup_error(h, tail));
    let mut st = inner.state.lock().unwrap();
    match &mut *st {
        State::Running(run) => {
            let monitor = run.monitor.take();
            *st = if closing {
                State::Closed { cleanup_error, monitor }
            } else {
                State::Failed {
                    dir: Some(dir.clone()),
                    error: format_sticky_error(primary, None, cleanup_head, tail, reconnect),
                    cleanup_error,
                    monitor,
                }
            };
        }
        State::Failed { error, cleanup_error: cur_ce, .. } => {
            let base = if primary.is_empty() { error.as_str() } else { primary };
            *error = format_sticky_error(base, None, cleanup_head, tail, reconnect);
            if cur_ce.is_none() && cleanup_error.is_some() {
                *cur_ce = cleanup_error;
            }
        }
        State::Closed { cleanup_error: cur_ce, .. } => {
            if cur_ce.is_none() && cleanup_error.is_some() {
                *cur_ce = cleanup_error;
            }
        }
        State::Idle => {}
    }
}

fn spawn_monitor(
    weak: Weak<LazyPrivateInner>,
    handle: SessionHandle,
    mut child: ChildSession,
    stop_rx: mpsc::Receiver<StopCmd>,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new().name("kmscua-lazy-mon".into()).spawn(move || loop {
        if weak.upgrade().is_none_or(|i| i.closing.load(Ordering::Acquire)) {
            stop_monitor(&weak, &handle, &mut child, StopCmd::Shutdown);
            return;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // Publish death immediately BEFORE draining stderr so no concurrent tool call
                // can publish a stale frame while `control.sock` lingers.
                child.mark_reaped();
                let status_head = format!("private desktop exited unexpectedly ({status})");
                handle.alive_flag.store(false, Ordering::SeqCst);
                *handle.exit_reason.lock().unwrap() =
                    Some(format_sticky_error(&status_head, None, None, "", true));
                update_monitor_state(&weak, &handle.dir, &status_head, None, "", true, false);

                child.stderr.drain_bounded(Duration::from_millis(60));
                let tail = child.stderr.format_tail();
                *handle.exit_reason.lock().unwrap() =
                    Some(format_sticky_error(&status_head, None, None, &tail, true));
                update_monitor_state(&weak, &handle.dir, &status_head, None, &tail, true, false);
                return;
            }
            Ok(None) => {}
            Err(e) => {
                stop_monitor(
                    &weak,
                    &handle,
                    &mut child,
                    StopCmd::RetireFailed(format!("poll private desktop failed: {e}")),
                );
                return;
            }
        }
        match stop_rx.recv_timeout(POLL_SLICE) {
            Ok(cmd) => {
                stop_monitor(&weak, &handle, &mut child, cmd);
                return;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stop_monitor(&weak, &handle, &mut child, StopCmd::Shutdown);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    })
}

fn stop_monitor(
    weak: &Weak<LazyPrivateInner>,
    handle: &SessionHandle,
    child: &mut ChildSession,
    cmd: StopCmd,
) {
    handle.alive_flag.store(false, Ordering::SeqCst);
    let out = child.shutdown_cooperative("private desktop shutdown");
    let (primary, close) = match &cmd {
        StopCmd::RetireFailed(cause) => (cause.as_str(), false),
        StopCmd::Shutdown => ("", true),
    };
    update_monitor_state(weak, &handle.dir, primary, out.head.as_deref(), &out.stderr_tail, false, close);
}

impl LazyPrivateBackend {
    pub fn new(cfg: LazyPrivateConfig) -> Self {
        Self {
            inner: Arc::new(LazyPrivateInner {
                cfg,
                closing: AtomicBool::new(false),
                state: Mutex::new(State::Idle),
                lifecycle: Arc::new(tokio::sync::Mutex::new(())),
                active_launch_cancel: Mutex::new(None),
            }),
        }
    }

    pub(crate) fn tablet_enabled(&self) -> bool {
        self.inner.cfg.tablet
    }

    pub fn begin_shutdown(&self) {
        self.inner.closing.store(true, Ordering::Release);
        if let Some(cancel) = self.inner.active_launch_cancel.lock().unwrap().as_ref() {
            cancel.store(true, Ordering::Release);
        }
        let _ = self.inner.signal_shutdown_locked(&mut self.inner.state.lock().unwrap(), false);
    }

    pub async fn finish_shutdown(&self) -> Result<()> {
        self.begin_shutdown();
        let _lifecycle_guard = self.inner.lifecycle.lock().await;
        let monitor = self.inner.signal_shutdown_locked(&mut self.inner.state.lock().unwrap(), true);
        if let Some(handle) = monitor {
            match tokio::task::spawn_blocking(move || handle.join()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => bail!("lazy private desktop monitor thread panicked"),
                Err(e) => bail!("join lazy private desktop monitor failed: {e}"),
            }
        }
        let err = match &*self.inner.state.lock().unwrap() {
            State::Failed { cleanup_error, .. } | State::Closed { cleanup_error, .. } => {
                cleanup_error.clone()
            }
            _ => None,
        };
        if let Some(e) = err {
            bail!("{e}");
        }
        Ok(())
    }

    pub fn retire_failed(&self, cause: impl Into<String>) {
        let cause = cause.into();
        let mut st = self.inner.state.lock().unwrap();
        if let State::Running(run) = &mut *st {
            let dir = Some(run.handle.dir.clone());
            run.handle.alive_flag.store(false, Ordering::SeqCst);
            let _ = run.stop_tx.send(StopCmd::RetireFailed(cause.clone()));
            let monitor = run.monitor.take();
            *st = State::Failed { dir, error: cause, cleanup_error: None, monitor };
        }
    }

    pub fn is_committed_pin_still_live_fast(&self, pin_id: (u64, u64)) -> bool {
        matches!(
            &*self.inner.state.lock().unwrap(),
            State::Running(run) if run.handle.desktop.socket_pin_id() == pin_id && run.handle.is_alive()
        )
    }

    pub fn observe_committed_pin(&self, pin_id: (u64, u64)) -> CommittedPinObservation {
        let session = match &*self.inner.state.lock().unwrap() {
            State::Running(run) if run.handle.is_alive() => run.handle.clone(),
            State::Running(run) => {
                return CommittedPinObservation::Exited(
                    run.handle.exit_reason_or("private desktop exited during request"),
                );
            }
            State::Failed { error, .. } => return CommittedPinObservation::Exited(error.clone()),
            _ => return CommittedPinObservation::Exited("private desktop exited during request".into()),
        };
        if session.desktop.socket_pin_id() != pin_id {
            return CommittedPinObservation::Replaced;
        }
        match session.desktop.check_live_pin_status() {
            PrivatePinStatus::Replaced => CommittedPinObservation::Replaced,
            PrivatePinStatus::Missing => CommittedPinObservation::Missing,
            PrivatePinStatus::Indeterminate(detail) => CommittedPinObservation::Indeterminate(detail),
            PrivatePinStatus::Matching(cur_id) if cur_id == pin_id => {
                if self.is_committed_pin_still_live_fast(pin_id) {
                    CommittedPinObservation::Live
                } else {
                    CommittedPinObservation::Exited(
                        session.exit_reason_or("private desktop exited during request"),
                    )
                }
            }
            PrivatePinStatus::Matching(_) => CommittedPinObservation::Replaced,
        }
    }

    pub fn current_indeterminate_doctor(&self, detail: &str, buttons: Option<Handedness>) -> String {
        let dir = match &*self.inner.state.lock().unwrap() {
            State::Running(run) => Some(run.handle.dir.clone()),
            State::Failed { dir, .. } => dir.clone(),
            _ => None,
        };
        format_failed_doctor(dir.as_deref(), detail, buttons)
    }

    pub fn current_failed_doctor(&self, buttons: Option<Handedness>) -> String {
        let (dir, err) = match &*self.inner.state.lock().unwrap() {
            State::Failed { dir, error, .. } => (dir.clone(), error.clone()),
            State::Running(run) => {
                (Some(run.handle.dir.clone()), "cannot verify private desktop socket pin".into())
            }
            _ => (None, "private desktop session unavailable".into()),
        };
        format_failed_doctor(dir.as_deref(), &err, buttons)
    }

    pub fn empty_screen_hint_for_pin(&self, expected_pin: Option<(u64, u64)>) -> Option<String> {
        let session = self.running_session().filter(SessionHandle::is_alive)?;
        if expected_pin.is_some_and(|want| session.desktop.socket_pin_id() != want) {
            return None;
        }
        if !matches!(session.desktop.check_live_pin_status(), PrivatePinStatus::Matching(_))
            || !self.is_committed_pin_still_live_fast(session.desktop.socket_pin_id())
        {
            return None;
        }
        let quoted =
            session.run_argv_prefix().iter().map(|arg| posix_shell_quote(arg)).collect::<Vec<_>>().join(" ");
        Some(format!(
            "No app windows yet. Run {quoted} PROGRAM in a shell on this host, then take another screenshot."
        ))
    }

    pub(crate) fn active_endpoint(&self) -> Endpoint {
        self.running_session()
            .filter(SessionHandle::is_alive)
            .map_or(Endpoint::Untracked, |s| s.desktop.endpoint())
    }

    pub(crate) fn running_session(&self) -> Option<SessionHandle> {
        match &*self.inner.state.lock().unwrap() {
            State::Running(run) => Some(run.handle.clone()),
            _ => None,
        }
    }

    pub(crate) fn doctor_non_running(&self, buttons: Option<Handedness>) -> String {
        match &*self.inner.state.lock().unwrap() {
            State::Failed { dir, error, .. } => format_failed_doctor(dir.as_deref(), error, buttons),
            State::Closed { .. } => format_failed_doctor(None, "private desktop session is closed", buttons),
            State::Idle => format_failed_doctor(None, "lazy private desktop has not started yet", buttons),
            State::Running(run) => {
                format_failed_doctor(Some(&run.handle.dir), "lazy private desktop state changed", buttons)
            }
        }
    }

    pub(crate) fn verify_session_live(&self, session: &SessionHandle) -> std::result::Result<(), String> {
        if !session.is_alive() {
            let reason = session.exit_reason_or("private desktop exited unexpectedly");
            self.retire_failed(reason.clone());
            return Err(reason);
        }
        match session.desktop.check_live_pin_status() {
            PrivatePinStatus::Matching(_) => Ok(()),
            PrivatePinStatus::Replaced => {
                self.retire_failed("private session replaced");
                Err("private session replaced".into())
            }
            PrivatePinStatus::Missing => {
                self.retire_failed("private desktop control socket disappeared");
                Err("private desktop control socket disappeared".into())
            }
            PrivatePinStatus::Indeterminate(detail) => {
                Err(format!("cannot verify private desktop socket pin: {detail}"))
            }
        }
    }

    pub(crate) fn active_session(&self) -> Result<SessionHandle> {
        let session = match &*self.inner.state.lock().unwrap() {
            State::Running(run) => run.handle.clone(),
            State::Failed { error, .. } => bail!("{error}"),
            State::Closed { .. } => bail!("private desktop session is closed"),
            State::Idle => bail!("lazy private desktop has not been initialized"),
        };
        self.verify_session_live(&session).map_err(|msg| anyhow::anyhow!("{msg}"))?;
        Ok(session)
    }

    async fn teardown_launched(&self, mut launched: super::child::LaunchedDesktop, sticky: Option<String>) {
        let dir = launched.dir.clone();
        let label =
            if sticky.is_some() { "failed lazy desktop cleanup" } else { "cancelled lazy desktop cleanup" };
        let out = tokio::task::spawn_blocking(move || launched.child.shutdown_cooperative(label)).await.ok();
        apply_post_launch_cleanup(&self.inner, Some(dir), sticky, out);
    }

    pub async fn ensure_started<F>(
        &self,
        tool_name: &str,
        ct_cancelled: impl Fn() -> bool,
        ct_fut: impl std::future::Future<Output = ()>,
        shutdown_rx: &tokio::sync::watch::Receiver<bool>,
        commit_endpoint: F,
    ) -> std::result::Result<LazyAdmission, rmcp::ErrorData>
    where
        F: FnOnce(&PrivateDesktop) -> Result<(u64, u64)>,
    {
        let fail_or_doctor = |msg: String| {
            if tool_name == "doctor" {
                Ok(LazyAdmission::FailedDiagnostic)
            } else {
                Err(rmcp::ErrorData::internal_error(msg, None))
            }
        };
        let check_open = || {
            if ct_cancelled() {
                Err(rmcp::ErrorData::internal_error("request cancelled", None))
            } else if self.inner.closing.load(Ordering::Acquire) || *shutdown_rx.borrow() {
                Err(rmcp::ErrorData::internal_error("server shutting down", None))
            } else {
                Ok(())
            }
        };

        tokio::pin!(ct_fut);
        let deadline = Instant::now() + self.inner.cfg.launch_timeout;
        check_open()?;

        let mut shut = shutdown_rx.clone();
        let lock = tokio::select! {
            biased;
            _ = &mut ct_fut => return Err(rmcp::ErrorData::internal_error("request cancelled", None)),
            _ = wait_true(&mut shut) => return Err(rmcp::ErrorData::internal_error("server shutting down", None)),
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                return fail_or_doctor("timed out waiting for lazy private desktop lock".into());
            }
            guard = self.inner.lifecycle.clone().lock_owned() => guard,
        };
        check_open()?;

        let fast_result = match &*self.inner.state.lock().unwrap() {
            State::Running(run) if run.handle.is_alive() => Some(Ok(LazyAdmission::Ready)),
            State::Running(run) => {
                Some(Err((true, run.handle.exit_reason_or("private desktop exited unexpectedly"))))
            }
            State::Failed { error, .. } => Some(Err((false, error.clone()))),
            State::Closed { .. } => {
                return Err(rmcp::ErrorData::internal_error("server shutting down", None))
            }
            State::Idle => None,
        };
        if let Some(res) = fast_result {
            return match res {
                Ok(adm) => Ok(adm),
                Err((retire, msg)) => {
                    if retire {
                        self.retire_failed(msg.clone());
                    }
                    fail_or_doctor(msg)
                }
            };
        }

        let cancel = Arc::new(AtomicBool::new(false));
        *self.inner.active_launch_cancel.lock().unwrap() = Some(cancel.clone());
        let (cfg, c_bg, i_bg) = (self.inner.cfg.clone(), cancel.clone(), self.inner.clone());
        let task = tokio::task::spawn_blocking(move || launch_and_open(&cfg, &c_bg, &i_bg.closing, deadline));
        let mut guard = LaunchCleanupGuard {
            inner: self.inner.clone(),
            lock: Some(lock),
            cancel,
            task: Some(task),
            sticky_override: None,
        };

        let mut shut_launch = shutdown_rx.clone();
        let outcome = tokio::select! {
            biased;
            _ = &mut ct_fut => return Err(rmcp::ErrorData::internal_error("request cancelled", None)),
            _ = wait_true(&mut shut_launch) => return Err(rmcp::ErrorData::internal_error("server shutting down", None)),
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                let msg = "timed out waiting for private desktop readiness".to_owned();
                guard.sticky_override = Some(msg.clone());
                drop(guard);
                return fail_or_doctor(msg);
            }
            res = guard.task.as_mut().unwrap() => res,
        };

        let _lock = guard.disarm();
        let mut launched = match outcome {
            Ok(LaunchOutcome::Ready(l)) => l,
            Ok(LaunchOutcome::CancelledClean) => {
                return check_open().and(Err(rmcp::ErrorData::internal_error("request cancelled", None)))
            }
            Ok(LaunchOutcome::Failed { dir, error, cleanup_error }) => {
                record_launch_failure(&self.inner, dir, error.clone(), cleanup_error);
                return if ct_cancelled() {
                    Err(rmcp::ErrorData::internal_error("request cancelled", None))
                } else {
                    fail_or_doctor(error)
                };
            }
            Err(e) => {
                let msg = format!("lazy private desktop startup aborted unexpectedly: {e}");
                record_launch_failure(&self.inner, None, msg.clone(), None);
                return fail_or_doctor(msg);
            }
        };

        let abort = if let Err(open_err) = check_open() {
            Some((false, open_err.message.into_owned()))
        } else if Instant::now() >= deadline {
            Some((true, "timed out before committing private desktop session".into()))
        } else if let Ok(Some(st)) = launched.child.try_wait() {
            Some((true, format!("private desktop exited unexpectedly ({st}) before commit")))
        } else if let Err(e) = launched.desktop.verify_live_pin() {
            Some((true, format!("private desktop pin invalid before commit: {e:#}")))
        } else if let Err(e) = commit_endpoint(&launched.desktop) {
            Some((true, format!("private desktop endpoint commit failed: {e:#}")))
        } else {
            None
        };
        if let Some((sticky, msg)) = abort {
            self.teardown_launched(launched, sticky.then(|| msg.clone())).await;
            return if sticky {
                fail_or_doctor(msg)
            } else {
                Err(rmcp::ErrorData::internal_error(msg, None))
            };
        }

        let handle = SessionHandle {
            dir: launched.dir,
            dir_str: launched.dir_str,
            exe_str: launched.exe_str,
            desktop: launched.desktop,
            alive_flag: Arc::new(AtomicBool::new(true)),
            exit_reason: Arc::new(Mutex::new(None)),
        };
        let (stop_tx, stop_rx) = mpsc::channel();
        let monitor =
            match spawn_monitor(Arc::downgrade(&self.inner), handle.clone(), launched.child, stop_rx) {
                Ok(h) => h,
                Err(e) => {
                    let msg = format!("spawn lazy private desktop monitor failed: {e}");
                    record_launch_failure(&self.inner, Some(handle.dir), msg.clone(), None);
                    return fail_or_doctor(msg);
                }
            };

        let mut st = self.inner.state.lock().unwrap();
        if self.inner.closing.load(Ordering::Acquire) {
            handle.alive_flag.store(false, Ordering::SeqCst);
            let _ = stop_tx.send(StopCmd::Shutdown);
            let prev_err = match &mut *st {
                State::Closed { cleanup_error, .. } | State::Failed { cleanup_error, .. } => {
                    cleanup_error.take()
                }
                _ => None,
            };
            *st = State::Closed { cleanup_error: prev_err, monitor: Some(monitor) };
            return Err(rmcp::ErrorData::internal_error("server shutting down", None));
        }
        *st = State::Running(RunningSession { handle, stop_tx, monitor: Some(monitor) });
        Ok(LazyAdmission::Ready)
    }
}

async fn wait_true(rx: &mut tokio::sync::watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}
