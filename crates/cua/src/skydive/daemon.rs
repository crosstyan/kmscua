//! Idle-standby resident daemon and JSONL UDS control client for `cua skydive`.
//!
//! In `standby` mode the daemon captures 0 FPS and opens no network sockets.
//! `cua skydive send <PROMPT>` wakes a warm `cua-skydive` session (or injects
//! a follow-up prompt into the running session with zero WebRTC cold-start).
//! After `--idle-ttl` seconds of inactivity, the daemon cleanly terminates the
//! child session and returns to 0-FPS `standby`.

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use kmscua_proto::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::control::Control;
use super::overlay::OverlayMode;
use super::{run_session, SessionConfig, SessionObserver};

const MAX_UDS_LINE: u64 = 32 * 1024;
const UDS_TIMEOUT: Duration = Duration::from_secs(15);

static SHUTDOWN_SIGNAL: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: i32) {
    SHUTDOWN_SIGNAL.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() {
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    SHUTDOWN_SIGNAL.store(false, Ordering::Relaxed);
    unsafe extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    // SAFETY: `handle_signal` only performs a lock-free atomic store.
    unsafe {
        signal(SIGINT, handle_signal);
        signal(SIGTERM, handle_signal);
    }
}

fn current_uid() -> u32 {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: `getuid` has no preconditions on Linux.
    unsafe { getuid() }
}

pub(super) fn resolve_socket_path(explicit: Option<&Path>) -> PathBuf {
    resolve_socket_path_with(explicit, &|k| std::env::var_os(k), current_uid())
}

fn resolve_socket_path_with(
    explicit: Option<&Path>,
    lookup: &impl Fn(&str) -> Option<OsString>,
    uid: u32,
) -> PathBuf {
    if let Some(p) = explicit.filter(|p| !p.as_os_str().is_empty()) {
        return p.to_path_buf();
    }
    if let Some(xdg) = lookup("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("kmscua").join("skydive.sock");
    }
    PathBuf::from(format!("/tmp/kmscua-{uid}")).join("skydive.sock")
}

#[derive(clap::Args, Debug)]
#[command(group(clap::ArgGroup::new("serve_source").required(true).args(["display","synthetic","private"])))]
pub(crate) struct ServeArgs {
    /// Control socket path (default $XDG_RUNTIME_DIR/kmscua/skydive.sock).
    #[arg(long, env = "KMSCUA_SKYDIVE_SOCK", value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Seconds of inactivity before dropping back to 0-FPS standby (0 disables).
    #[arg(long, default_value_t = 180, value_name = "SECS")]
    pub idle_ttl: u64,
    /// Share the primary output by connector name. Requires a DMA-BUF grant.
    #[arg(long)]
    pub display: Option<String>,
    /// Generate a moving shape without opening the desktop or daemon.
    #[arg(long)]
    pub synthetic: bool,
    /// Permit real input on the selected desktop. Physical input also requires seat monitoring.
    #[arg(long, requires = "connect", conflicts_with = "synthetic")]
    pub execute: bool,
    /// Optional attempt cap per session (default: unlimited).
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=5000))]
    pub max_actions: Option<u16>,
    /// GNOME Shell controls or visible annotations. Ink is captured in outgoing video.
    #[arg(long, conflicts_with_all = ["private", "synthetic"])]
    pub overlay: Option<OverlayMode>,
    /// Route STUN, UDP media, and signaling directly over a Cage L3 TUN interface.
    #[arg(long, value_name = "IFACE", env = "KMSCUA_SKYDIVE_TUN")]
    pub netns_tun: Option<String>,
    /// Contact Skydive using the Codex ChatGPT sign-in. Shares video and consumes usage.
    #[arg(long)]
    pub connect: bool,
    /// Declare macOS in the hosted computer protocol.
    #[arg(long, requires = "connect")]
    pub macos_compat: bool,
    /// Tell Skydive this display uses GNOME on Linux, including the Super shortcut.
    #[arg(long, requires = "connect", conflicts_with_all = ["private", "synthetic"])]
    pub gnome: bool,
    /// Show the last label as a native notification after a session ends.
    #[arg(long)]
    pub notify: bool,
    /// Maximum video frame rate.
    #[arg(long, default_value_t = 12, value_parser = clap::value_parser!(u8).range(1..=30))]
    pub fps: u8,
}

#[derive(clap::Subcommand, Debug)]
pub(crate) enum Subcmd {
    /// Run a resident idle-standby Skydive daemon listening on a Unix socket.
    Serve(ServeArgs),
    /// Wake the daemon or send a follow-up prompt into the warm session.
    Send {
        /// Daemon control socket (or KMSCUA_SKYDIVE_SOCK).
        #[arg(long, env = "KMSCUA_SKYDIVE_SOCK", value_name = "PATH")]
        socket: Option<PathBuf>,
        /// Prompt text to send.
        prompt: String,
    },
    /// Pause frames and actions in the active session.
    Pause {
        /// Daemon control socket (or KMSCUA_SKYDIVE_SOCK).
        #[arg(long, env = "KMSCUA_SKYDIVE_SOCK", value_name = "PATH")]
        socket: Option<PathBuf>,
    },
    /// Resume a paused session (optionally with a new prompt).
    Resume {
        /// Daemon control socket (or KMSCUA_SKYDIVE_SOCK).
        #[arg(long, env = "KMSCUA_SKYDIVE_SOCK", value_name = "PATH")]
        socket: Option<PathBuf>,
        /// Optional replacement instruction.
        prompt: Option<String>,
    },
    /// Stop the active WebRTC session and return the daemon to 0-FPS standby.
    Stop {
        /// Daemon control socket (or KMSCUA_SKYDIVE_SOCK).
        #[arg(long, env = "KMSCUA_SKYDIVE_SOCK", value_name = "PATH")]
        socket: Option<PathBuf>,
    },
    /// Query daemon state, session duration, idle time, and counters.
    Status {
        /// Daemon control socket (or KMSCUA_SKYDIVE_SOCK).
        #[arg(long, env = "KMSCUA_SKYDIVE_SOCK", value_name = "PATH")]
        socket: Option<PathBuf>,
        /// Print raw JSON status.
        #[arg(long)]
        json: bool,
    },
    /// Stop any active session and shut down the daemon cleanly.
    Shutdown {
        /// Daemon control socket (or KMSCUA_SKYDIVE_SOCK).
        #[arg(long, env = "KMSCUA_SKYDIVE_SOCK", value_name = "PATH")]
        socket: Option<PathBuf>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum RpcRequest {
    Send { prompt: String },
    Pause,
    Resume { prompt: Option<String> },
    Stop,
    Status,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StatusPayload {
    pub state: String,
    pub prompt: Option<String>,
    pub source: String,
    pub connect: bool,
    pub execute: bool,
    pub idle_ttl_secs: u64,
    pub session_secs: u64,
    pub idle_secs: u64,
    pub actions_dispatched: u64,
    pub sessions_started: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug)]
struct SocketGuard(PathBuf);
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn bind_listener(socket_path: &Path) -> Result<(UnixListener, SocketGuard)> {
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() {
            if !parent.exists() {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)
                    .with_context(|| format!("create socket dir {}", parent.display()))?;
            }
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("chmod 0700 {}", parent.display()))?;
        }
    }
    if socket_path.symlink_metadata().is_ok() {
        match UnixStream::connect(socket_path) {
            Ok(_) => bail!(
                "another skydive daemon is already listening on {}",
                socket_path.display()
            ),
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                fs::remove_file(socket_path).with_context(|| {
                    format!("remove stale socket {}", socket_path.display())
                })?;
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("existing path at {} is unusable", socket_path.display())
                });
            }
        }
    }
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("bind skydive daemon socket {}", socket_path.display()))?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 0600 {}", socket_path.display()))?;
    listener.set_nonblocking(true)?;
    Ok((listener, SocketGuard(socket_path.to_path_buf())))
}

enum SessionPhase {
    Starting,
    Connected(Control),
    Stopping,
}

impl SessionPhase {
    fn control(&self) -> Option<Control> {
        match self {
            Self::Connected(ctl) => Some(ctl.clone()),
            _ => None,
        }
    }
}

struct ActiveSession {
    id: u64,
    phase: SessionPhase,
    started_at: Instant,
    last_activity: Instant,
    prompt: String,
    handle: Option<JoinHandle<()>>,
}

struct DaemonState {
    active: Option<ActiveSession>,
    sessions_started: u64,
    actions_dispatched: u64,
    last_error: Option<String>,
    shutdown: bool,
}

struct DaemonObserver {
    session_id: u64,
    state: Arc<Mutex<DaemonState>>,
    ready: Mutex<Option<mpsc::SyncSender<Result<()>>>>,
}

impl DaemonObserver {
    fn signal_ready(&self, result: Result<()>) {
        if let Some(tx) = self.ready.lock().unwrap().take() {
            let _ = tx.send(result);
        }
    }
}

impl SessionObserver for DaemonObserver {
    fn on_control(&self, ctl: Control) {
        {
            let mut st = self.state.lock().unwrap();
            let Some(act) = st.active.as_mut().filter(|a| {
                a.id == self.session_id && matches!(a.phase, SessionPhase::Starting)
            }) else {
                drop(st);
                ctl.stop();
                return;
            };
            act.phase = SessionPhase::Connected(ctl);
            act.last_activity = Instant::now();
        }
        self.signal_ready(Ok(()));
    }

    fn on_activity(&self) {
        let mut st = self.state.lock().unwrap();
        if let Some(act) = st.active.as_mut().filter(|a| a.id == self.session_id) {
            act.last_activity = Instant::now();
        }
    }

    fn on_action_dispatched(&self) {
        let mut st = self.state.lock().unwrap();
        st.actions_dispatched += 1;
        if let Some(act) = st.active.as_mut().filter(|a| a.id == self.session_id) {
            act.last_activity = Instant::now();
        }
    }
}

fn source_label(cfg: &SessionConfig) -> String {
    if cfg.synthetic {
        "synthetic".into()
    } else if let Some(dir) = &cfg.private_dir {
        format!("private:{}", dir.display())
    } else if let Some(disp) = &cfg.display {
        format!("display:{disp}")
    } else {
        "unknown".into()
    }
}

fn status_snapshot(
    state: &Arc<Mutex<DaemonState>>,
    cfg: &SessionConfig,
    idle_ttl: u64,
) -> StatusPayload {
    let st = state.lock().unwrap();
    let (state_str, prompt, session_secs, idle_secs) = match &st.active {
        None => ("standby".to_owned(), None, 0, 0),
        Some(act) => {
            let s = match &act.phase {
                SessionPhase::Connected(ctl) => {
                    let (_, paused) = ctl.snapshot();
                    if paused { "paused" } else { "running" }
                }
                SessionPhase::Starting => "starting",
                SessionPhase::Stopping => "stopping",
            };
            (
                s.to_owned(),
                Some(act.prompt.clone()),
                act.started_at.elapsed().as_secs(),
                act.last_activity.elapsed().as_secs(),
            )
        }
    };
    StatusPayload {
        state: state_str,
        prompt,
        source: source_label(cfg),
        connect: cfg.connect,
        execute: cfg.execute,
        idle_ttl_secs: idle_ttl,
        session_secs,
        idle_secs,
        actions_dispatched: st.actions_dispatched,
        sessions_started: st.sessions_started,
        last_error: st.last_error.clone(),
    }
}

fn stop_active_session(state: &Arc<Mutex<DaemonState>>) {
    let (session_id, ctl, handle) = {
        let mut st = state.lock().unwrap();
        let Some(act) = st.active.as_mut() else {
            return;
        };
        let phase = std::mem::replace(&mut act.phase, SessionPhase::Stopping);
        (act.id, phase.control(), act.handle.take())
    };
    if let Some(ctl) = ctl {
        ctl.stop();
    }
    if let Some(handle) = handle {
        let _ = handle.join();
    }
    let mut st = state.lock().unwrap();
    if st.active.as_ref().is_some_and(|a| a.id == session_id) {
        st.active = None;
    }
}

fn handle_send(
    client: &Client,
    cfg: &SessionConfig,
    state: &Arc<Mutex<DaemonState>>,
    prompt: String,
) -> Result<Value> {
    let trimmed = prompt.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 16384,
        "expected 1–16384 bytes of prompt text"
    );
    let prompt = trimmed.to_owned();

    let existing = {
        let st = state.lock().unwrap();
        match st.active.as_ref().map(|s| &s.phase) {
            Some(SessionPhase::Connected(ctl)) if !ctl.stopped() => Some((ctl.clone(), st.sessions_started)),
            Some(SessionPhase::Starting) => bail!("session is still starting"),
            Some(SessionPhase::Stopping) => bail!("session is stopping"),
            _ => None,
        }
    };

    if let Some((ctl, sessions_started)) = existing {
        let (_, paused) = ctl.snapshot();
        if paused {
            ctl.command(&format!(":resume {prompt}"))?;
        } else {
            ctl.command(&prompt)?;
        }
        let mut st = state.lock().unwrap();
        if let Some(act) = st.active.as_mut() {
            act.prompt = prompt;
            act.last_activity = Instant::now();
        }
        return Ok(json!({
            "ok": true,
            "state": "running",
            "reused": true,
            "sessions_started": sessions_started,
        }));
    }

    // Reap any stale finished handle before waking a fresh session.
    stop_active_session(state);

    // Cold path: wake from standby into a new warm session.
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
    let session_id = {
        let mut st = state.lock().unwrap();
        st.sessions_started += 1;
        let id = st.sessions_started;
        let now = Instant::now();
        st.last_error = None;
        st.active = Some(ActiveSession {
            id,
            phase: SessionPhase::Starting,
            started_at: now,
            last_activity: now,
            prompt: prompt.clone(),
            handle: None,
        });
        id
    };

    let obs = Arc::new(DaemonObserver {
        session_id,
        state: state.clone(),
        ready: Mutex::new(Some(ready_tx)),
    });
    let client_bg = client.clone();
    let cfg_bg = cfg.clone();
    let state_bg = state.clone();
    let prompt_bg = prompt.clone();
    let obs_bg = obs.clone();

    let handle = thread::Builder::new()
        .name(format!("skydive-session-{session_id}"))
        .spawn(move || {
            let res = run_session(&client_bg, &cfg_bg, &prompt_bg, false, Some(obs_bg.clone()));
            match res {
                Ok(()) => {
                    obs_bg.signal_ready(Ok(()));
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    obs_bg.signal_ready(Err(anyhow::anyhow!("{msg}")));
                    let mut st = state_bg.lock().unwrap();
                    let was_stopping = st
                        .active
                        .as_ref()
                        .is_some_and(|a| a.id == session_id && matches!(a.phase, SessionPhase::Stopping));
                    if !was_stopping {
                        eprintln!("Skydive session error: {msg}");
                        st.last_error = Some(msg);
                    }
                }
            }
            let mut st = state_bg.lock().unwrap();
            if st.active.as_ref().is_some_and(|a| a.id == session_id) {
                st.active = None;
            }
        }).inspect_err(|_| state.lock().unwrap().active = None)?;

    {
        let mut st = state.lock().unwrap();
        if let Some(act) = st.active.as_mut().filter(|a| a.id == session_id) {
            act.handle = Some(handle);
        }
    }

    match ready_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(())) => Ok(json!({
            "ok": true,
            "state": "running",
            "reused": false,
            "sessions_started": session_id,
        })),
        Ok(Err(e)) => {
            stop_active_session(state);
            Err(e)
        }
        Err(_) => {
            stop_active_session(state);
            bail!("timed out starting skydive session");
        }
    }
}

fn handle_request(
    client: &Client,
    cfg: &SessionConfig,
    idle_ttl: u64,
    state: &Arc<Mutex<DaemonState>>,
    req: RpcRequest,
) -> Value {
    let result: Result<Value> = match req {
        RpcRequest::Send { prompt } => handle_send(client, cfg, state, prompt),
        RpcRequest::Pause => (|| {
            let ctl = {
                let st = state.lock().unwrap();
                st.active
                    .as_ref()
                    .and_then(|a| a.phase.control())
                    .context("no active session to pause")?
            };
            ctl.command(":pause")?;
            let mut st = state.lock().unwrap();
            if let Some(act) = st.active.as_mut() {
                act.last_activity = Instant::now();
            }
            Ok(json!({ "ok": true, "state": "paused" }))
        })(),
        RpcRequest::Resume { prompt } => (|| {
            let ctl = {
                let st = state.lock().unwrap();
                st.active
                    .as_ref()
                    .and_then(|a| a.phase.control())
                    .context("no active session to resume")?
            };
            let clean = prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let cmd = match &clean {
                Some(p) => format!(":resume {p}"),
                None => ":resume".into(),
            };
            ctl.command(&cmd)?;
            let mut st = state.lock().unwrap();
            if let Some(act) = st.active.as_mut() {
                if let Some(p) = clean {
                    act.prompt = p;
                }
                act.last_activity = Instant::now();
            }
            Ok(json!({ "ok": true, "state": "running" }))
        })(),
        RpcRequest::Stop => {
            stop_active_session(state);
            Ok(json!({ "ok": true, "state": "standby" }))
        }
        RpcRequest::Status => {
            let snap = status_snapshot(state, cfg, idle_ttl);
            let mut v = serde_json::to_value(snap).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ok".into(), json!(true));
            }
            Ok(v)
        }
        RpcRequest::Shutdown => {
            {
                let mut st = state.lock().unwrap();
                st.shutdown = true;
            }
            stop_active_session(state);
            Ok(json!({ "ok": true, "state": "shutdown" }))
        }
    };
    match result {
        Ok(v) => v,
        Err(e) => json!({ "ok": false, "error": format!("{e:#}") }),
    }
}

fn serve_connection(
    mut stream: UnixStream,
    client: &Client,
    cfg: &SessionConfig,
    idle_ttl: u64,
    state: &Arc<Mutex<DaemonState>>,
) {
    let _ = stream.set_read_timeout(Some(UDS_TIMEOUT));
    let _ = stream.set_write_timeout(Some(UDS_TIMEOUT));
    let mut line = Vec::new();
    let read_res = BufReader::new(&mut stream)
        .take(MAX_UDS_LINE)
        .read_until(b'\n', &mut line);
    let reply = match read_res {
        Ok(0) => return,
        Ok(_) if line.last() != Some(&b'\n') => {
            json!({ "ok": false, "error": "request line too large or missing newline" })
        }
        Ok(_) => match serde_json::from_slice::<RpcRequest>(&line) {
            Ok(req) => handle_request(client, cfg, idle_ttl, state, req),
            Err(e) => json!({ "ok": false, "error": format!("invalid request JSON: {e}") }),
        },
        Err(e) => json!({ "ok": false, "error": format!("read failed: {e}") }),
    };
    if let Ok(mut bytes) = serde_json::to_vec(&reply) {
        bytes.push(b'\n');
        let _ = stream.write_all(&bytes);
        let _ = stream.flush();
    }
}

fn serve_daemon(client: &Client, private_dir: Option<&Path>, args: &ServeArgs) -> Result<()> {
    install_signal_handlers();
    let cfg = SessionConfig {
        display: args.display.clone(),
        private_dir: private_dir.map(Path::to_path_buf),
        synthetic: args.synthetic,
        interactive: true,
        execute: args.execute,
        max_actions: args.max_actions,
        overlay: args.overlay,
        netns_tun: args.netns_tun.clone(),
        connect: args.connect,
        macos_compat: args.macos_compat,
        gnome: args.gnome,
        notify: args.notify,
        fps: args.fps,
        seconds: 0,
    };
    let socket_path = resolve_socket_path(args.socket.as_deref());
    let (listener, _guard) = bind_listener(&socket_path)?;
    eprintln!(
        "Skydive daemon listening on {} (standby, source={}, idle_ttl={}s)",
        socket_path.display(),
        source_label(&cfg),
        args.idle_ttl
    );

    let state = Arc::new(Mutex::new(DaemonState {
        active: None,
        sessions_started: 0,
        actions_dispatched: 0,
        last_error: None,
        shutdown: false,
    }));

    let idle_ttl_dur = (args.idle_ttl > 0).then(|| Duration::from_secs(args.idle_ttl));
    let mut last_idle_check = Instant::now();

    loop {
        if SHUTDOWN_SIGNAL.load(Ordering::Relaxed) || state.lock().unwrap().shutdown {
            break;
        }
        if let Some(ttl) = idle_ttl_dur {
            if last_idle_check.elapsed() >= Duration::from_millis(250) {
                last_idle_check = Instant::now();
                let expired = {
                    let st = state.lock().unwrap();
                    st.active
                        .as_ref()
                        .is_some_and(|a| !matches!(a.phase, SessionPhase::Stopping) && a.last_activity.elapsed() >= ttl)
                };
                if expired {
                    eprintln!(
                        "Skydive session idle for {}s; returning to standby.",
                        args.idle_ttl
                    );
                    stop_active_session(&state);
                }
            }
        }
        match listener.accept() {
            Ok((stream, _)) => {
                serve_connection(stream, client, &cfg, args.idle_ttl, &state);
                if state.lock().unwrap().shutdown {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                eprintln!("Accept error on {}: {e}", socket_path.display());
                thread::sleep(Duration::from_millis(100));
            }
        }
    }

    stop_active_session(&state);
    Ok(())
}

fn rpc_call(socket: Option<&Path>, req: &Value) -> Result<Value> {
    let path = resolve_socket_path(socket);
    let mut stream = UnixStream::connect(&path).with_context(|| {
        format!(
            "connect to skydive daemon at {} (start it with `cua skydive serve`)",
            path.display()
        )
    })?;
    stream.set_read_timeout(Some(UDS_TIMEOUT))?;
    stream.set_write_timeout(Some(UDS_TIMEOUT))?;
    let mut out = serde_json::to_vec(req)?;
    out.push(b'\n');
    stream.write_all(&out)?;
    stream.flush()?;

    let mut line = Vec::new();
    BufReader::new(stream)
        .take(MAX_UDS_LINE)
        .read_until(b'\n', &mut line)?;
    ensure!(
        line.last() == Some(&b'\n'),
        "daemon closed connection or returned an oversized reply"
    );
    let reply: Value = serde_json::from_slice(&line).context("invalid daemon reply JSON")?;
    if reply["ok"].as_bool() != Some(true) {
        bail!(
            "{}",
            reply["error"]
                .as_str()
                .unwrap_or("skydive daemon returned an error")
        );
    }
    Ok(reply)
}

pub(super) fn run_subcmd(
    client: &Client,
    private_dir: Option<&Path>,
    cmd: &Subcmd,
) -> Result<()> {
    match cmd {
        Subcmd::Serve(args) => serve_daemon(client, private_dir, args),
        Subcmd::Send { socket, prompt } => {
            let reply = rpc_call(
                socket.as_deref(),
                &json!({ "op": "send", "prompt": prompt }),
            )?;
            let reused = reply["reused"].as_bool().unwrap_or(false);
            let n = reply["sessions_started"].as_u64().unwrap_or(0);
            println!(
                "{} (session #{n})",
                if reused {
                    "Sent to active session"
                } else {
                    "Started session"
                }
            );
            Ok(())
        }
        Subcmd::Pause { socket } => {
            rpc_call(socket.as_deref(), &json!({ "op": "pause" }))?;
            println!("Paused");
            Ok(())
        }
        Subcmd::Resume { socket, prompt } => {
            rpc_call(
                socket.as_deref(),
                &json!({ "op": "resume", "prompt": prompt }),
            )?;
            println!("Resumed");
            Ok(())
        }
        Subcmd::Stop { socket } => {
            rpc_call(socket.as_deref(), &json!({ "op": "stop" }))?;
            println!("Stopped (standby)");
            Ok(())
        }
        Subcmd::Status { socket, json: as_json } => {
            let reply = rpc_call(socket.as_deref(), &json!({ "op": "status" }))?;
            let status: StatusPayload = serde_json::from_value(reply)?;
            if *as_json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                println!(
                    "state={}  source={}  connect={}  execute={}  idle_ttl={}s  session={}s  idle={}s  actions={}  sessions={}",
                    status.state,
                    status.source,
                    status.connect,
                    status.execute,
                    status.idle_ttl_secs,
                    status.session_secs,
                    status.idle_secs,
                    status.actions_dispatched,
                    status.sessions_started
                );
                if let Some(p) = &status.prompt {
                    println!("prompt={p:?}");
                }
                if let Some(err) = &status.last_error {
                    println!("last_error={err:?}");
                }
            }
            Ok(())
        }
        Subcmd::Shutdown { socket } => {
            rpc_call(socket.as_deref(), &json!({ "op": "shutdown" }))?;
            println!("Shut down");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_default_and_override_socket_paths() {
        let explicit = Path::new("/tmp/custom.sock");
        assert_eq!(
            resolve_socket_path_with(Some(explicit), &|_| None, 1000),
            explicit
        );
        assert_eq!(
            resolve_socket_path_with(
                None,
                &|k| (k == "XDG_RUNTIME_DIR").then(|| OsString::from("/run/user/1000")),
                1000
            ),
            PathBuf::from("/run/user/1000/kmscua/skydive.sock")
        );
        assert_eq!(
            resolve_socket_path_with(None, &|_| None, 1000),
            PathBuf::from("/tmp/kmscua-1000/skydive.sock")
        );
    }

    #[test]
    fn recovers_stale_socket_and_rejects_live_listener() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "kmscua-sky-sock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sock = dir.join("skydive.sock");

        // Create and drop a listener without unlinking -> stale socket file.
        fs::create_dir_all(&dir)?;
        let stale = UnixListener::bind(&sock)?;
        drop(stale);
        assert!(sock.exists());

        // bind_listener must unlink the stale socket and bind cleanly.
        let (live, guard) = bind_listener(&sock)?;
        assert_eq!(fs::metadata(&sock)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dir)?.permissions().mode() & 0o777, 0o700);

        // A second bind_listener while `live` is active must fail loudly.
        let err = bind_listener(&sock).unwrap_err();
        assert!(format!("{err:#}").contains("already listening"));

        drop(live);
        drop(guard);
        assert!(!sock.exists());
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
