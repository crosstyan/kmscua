pub mod paths;
pub mod pointer;
pub mod procs;
pub mod scope;
pub mod server;
pub mod sway;
pub mod tablet;

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use rustix::fs::{fstat, open, symlinkat, FileType, Mode, OFlags};
use rustix::net::{listen, socketpair, AddressFamily, SocketFlags, SocketType};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use paths::{
    allocate_lazy_session_dir, allocate_runtime_and_home, bind_pinned_socket, current_uid, diag,
    is_safe_path_str, open_pinned_socket, open_session_dir, resolve_checkout_local_deps, resolve_tablet_so,
    validate_local_deps_usr, OwnedDir, PinnedSocket, VerifiedExe,
};
use pointer::Pointer;
use procs::{
    configure_child_pre_exec, is_aborted, parse_stat, read_bounded, require_working_pidfd,
    stop_managed_groups, sweep_session_orphans, EofMonitor, ManagedGroup, RegisteredRuns, StopControl,
    SysEnv,
};
use scope::{
    build_ready_line, can_use_auto_lazy_scope, cleanup_borrowed_if_outer_dead,
    connect_pinned_seqpacket_relay, join_verified_scope, receive_relay_handles, send_seqpacket_interruptible,
    supervise_scoped_launch, verify_scope_limits, write_ready_and_close, BorrowedDirs, BorrowedHandles,
    ScopeBoot, ScopedLaunchParams, SCOPE_BOOT_ENV,
};
use server::{
    readline_bounded, recv_until_eof_or_limit, run_interruptible, sendall_bounded, serve, FsCleanupTracker,
    PreviewServer, ServeParams,
};
use sway::{
    build_guest_env, check_geometry, dbus_config, new_app_id, raise_oom_score_adj, sway_launch_argv,
    validate_app_env, which_in_path, xwayland_display, EnvMap, MAX_APP_ENV_BYTES,
};
use tablet::Tablet;

pub use sway::{parse_memory_limit, parse_size};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadyRecord {
    pub v: u32,
    pub dir: String,
    pub dir_dev: u64,
    pub dir_ino: u64,
    pub control_dev: u64,
    pub control_ino: u64,
    pub width: u32,
    pub height: u32,
    pub tablet: bool,
    pub xwayland: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartMode {
    Idle,
    Program(Vec<OsString>),
    Mcp { cua: PathBuf, max_side: Option<u32> },
    Lazy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartOptions {
    pub directory: Option<PathBuf>,
    pub width: u32,
    pub height: u32,
    pub tablet: bool,
    pub xwayland: bool,
    pub memory_max: Option<(String, u64)>,
    pub memory_swap_max: Option<(String, u64)>,
    pub exit_on_stdin_eof: bool,
    pub mode: StartMode,
}

impl StartOptions {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (160..=4096).contains(&self.width) && (120..=4096).contains(&self.height),
            "size {}x{} outside 160x120..4096x4096",
            self.width,
            self.height
        );
        ensure!(
            !(self.memory_swap_max.is_some() && self.memory_max.is_none()),
            "--memory-swap-max requires --memory-max"
        );
        match &self.mode {
            StartMode::Lazy => {
                ensure!(self.exit_on_stdin_eof, "--lazy-session requires --exit-on-stdin-eof");
                ensure!(
                    self.directory.is_none(),
                    "--lazy-session cannot be combined with DIR, --mcp, or -- PROGRAM"
                );
            }
            StartMode::Idle => {
                ensure!(self.directory.is_some(), "session directory is required");
            }
            StartMode::Program(argv) => {
                ensure!(self.directory.is_some(), "session directory is required");
                ensure!(!argv.is_empty() && !argv[0].is_empty(), "a program is required after --");
            }
            StartMode::Mcp { cua, max_side } => {
                ensure!(self.directory.is_some(), "session directory is required");
                ensure!(!self.exit_on_stdin_eof, "cannot combine --exit-on-stdin-eof with --mcp");
                ensure!(
                    cua.is_absolute() && sway::is_executable_file(cua),
                    "--mcp requires an absolute path to an executable cua binary"
                );
                if let Some(ms) = max_side {
                    ensure!(*ms > 0, "--max-side must be > 0");
                }
            }
        }
        Ok(())
    }

    /// Build clean forwarded argv for inner `cua private start ...` (without `--memory-max`/`--memory-swap-max`).
    fn forwarded_start_argv(&self, norm_dir: Option<&Path>) -> Vec<OsString> {
        let mut argv: Vec<OsString> = Vec::new();
        if let Some(dir) = norm_dir.or(self.directory.as_deref()) {
            argv.push(dir.as_os_str().to_owned());
        }
        argv.push("--size".into());
        argv.push(format!("{}x{}", self.width, self.height).into());
        if self.tablet {
            argv.push("--tablet".into());
        }
        if self.xwayland {
            argv.push("--xwayland".into());
        }
        if self.exit_on_stdin_eof {
            argv.push("--exit-on-stdin-eof".into());
        }
        match &self.mode {
            StartMode::Lazy => {
                argv.push("--lazy-session".into());
            }
            StartMode::Idle => {}
            StartMode::Mcp { cua, max_side } => {
                argv.push("--mcp".into());
                argv.push(cua.as_os_str().to_owned());
                if let Some(ms) = max_side {
                    argv.push("--max-side".into());
                    argv.push(ms.to_string().into());
                }
            }
            StartMode::Program(prog) => {
                argv.push("--".into());
                argv.extend(prog.iter().cloned());
            }
        }
        argv
    }
}

fn dup_fd_cloexec(raw: i32) -> Result<OwnedFd> {
    let borrowed = unsafe { BorrowedFd::borrow_raw(raw) };
    rustix::io::fcntl_dupfd_cloexec(borrowed, 0)
        .map_err(std::io::Error::from)
        .with_context(|| format!("dup fd {raw}"))
}

fn redirect_stdin_to_devnull() -> Result<()> {
    let dn = open("/dev/null", OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
        .map_err(std::io::Error::from)
        .context("open /dev/null")?;
    let rc = unsafe { libc::dup2(dn.as_raw_fd(), libc::STDIN_FILENO) };
    ensure!(rc >= 0, "dup2(/dev/null, 0) failed: {}", std::io::Error::last_os_error());
    Ok(())
}

fn redirect_stdout_to_stderr() -> Result<()> {
    let _ = std::io::stdout().flush();
    let rc = unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) };
    ensure!(rc >= 0, "dup2(2, 1) failed: {}", std::io::Error::last_os_error());
    Ok(())
}

fn spawn_group(
    argv: &[OsString],
    env: &EnvMap,
    saved_mask: Option<libc::sigset_t>,
    pass_fd_to_3: Option<i32>,
) -> Result<ManagedGroup> {
    ensure!(!argv.is_empty(), "empty child argv");
    let prog = match argv[0].to_str() {
        Some(s) if !s.contains('/') => env
            .get(OsStr::new("PATH"))
            .and_then(|pe| which_in_path(s, pe))
            .map(PathBuf::into_os_string)
            .unwrap_or_else(|| argv[0].clone()),
        _ => argv[0].clone(),
    };
    let mut cmd = Command::new(&prog);
    cmd.args(&argv[1..]).env_clear().envs(env.iter()).stdin(Stdio::null());
    configure_child_pre_exec(&mut cmd, saved_mask, true, pass_fd_to_3.map(|fd| (fd, 3)));
    let child = cmd.spawn().with_context(|| format!("spawn {}", Path::new(&argv[0]).display()))?;
    Ok(ManagedGroup::from_pid(child.id() as i32))
}

/// Run the headless Sway private desktop supervisor (`cua private start ...`).
pub fn start(opts: StartOptions) -> Result<i32> {
    opts.validate()?;
    let stop_guard = StopControl::install_for_start()?;
    let stop = stop_guard.control.clone();
    let sys = SysEnv::default();
    let uid = current_uid();
    let lazy_session = matches!(opts.mode, StartMode::Lazy);

    // Pop internal scope bootstrap env BEFORE spawning any worker threads or children.
    let raw_scope_boot = std::env::var(SCOPE_BOOT_ENV).ok();
    if raw_scope_boot.is_some() {
        // SAFETY: Called on main thread before spawning any worker threads.
        unsafe {
            std::env::remove_var(SCOPE_BOOT_ENV);
        }
    }
    let scope_boot: Option<ScopeBoot> = raw_scope_boot
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .context("decode internal scope bootstrap metadata")?;
    let is_relay_inner = scope_boot.as_ref().is_some_and(|b| b.mode == "relay");

    let exe = VerifiedExe::verify_current()?;
    if let Some(ref boot) = scope_boot {
        ensure!(
            (exe.dev, exe.ino) == (boot.expected_exe_dev, boot.expected_exe_ino),
            "cua executable image changed between outer and scoped inner launch; restart cua"
        );
    }

    let mut ready_fd: Option<OwnedFd> = None;
    let mut inner_relay_sock: Option<OwnedFd> = None;
    let mut _eof_monitor: Option<EofMonitor> = None;

    if is_relay_inner {
        let boot = scope_boot.as_ref().unwrap();
        if let Some(ref rpath) = boot.relay_path {
            let rid = boot.relay_id.context("missing relay_id in scope boot")?;
            inner_relay_sock = Some(connect_pinned_seqpacket_relay(Path::new(rpath), rid)?);
        } else {
            let dup0 = dup_fd_cloexec(libc::STDIN_FILENO)?;
            redirect_stdin_to_devnull()?;
            inner_relay_sock = Some(dup0);
            if lazy_session {
                redirect_stdout_to_stderr()?;
            }
        }
    } else if opts.exit_on_stdin_eof {
        let stdin_fd = unsafe { BorrowedFd::borrow_raw(libc::STDIN_FILENO) };
        let st0 = fstat(stdin_fd)
            .map_err(std::io::Error::from)
            .context("cannot inspect stdin for --exit-on-stdin-eof")?;
        let ft = FileType::from_raw_mode(st0.st_mode);
        ensure!(
            ft == FileType::Fifo || ft == FileType::Socket,
            "--exit-on-stdin-eof requires a pipe or Unix socket on stdin"
        );
        let dup0 = dup_fd_cloexec(libc::STDIN_FILENO)?;
        redirect_stdin_to_devnull()?;
        if lazy_session {
            ready_fd = Some(dup_fd_cloexec(libc::STDOUT_FILENO)?);
            redirect_stdout_to_stderr()?;
        }
        _eof_monitor = Some(EofMonitor::spawn(dup0, stop.clone())?);
    }

    let local_deps = resolve_checkout_local_deps(&exe);
    let tablet_override = std::env::var_os("KMSCUA_TABLET_SO");

    // Outer scoped supervision path for explicit --memory-max or auto-scoped lazy sessions.
    if scope_boot.is_none() && (opts.memory_max.is_some() || lazy_session) {
        let norm_dir = opts.directory.as_deref().map(paths::normalize_no_resolve).transpose()?;
        let forwarded_argv = opts.forwarded_start_argv(norm_dir.as_deref());
        let need_scope = if opts.memory_max.is_some() {
            true
        } else {
            match can_use_auto_lazy_scope(&forwarded_argv, &sys, &stop) {
                Ok(yes) => yes,
                Err(e) if is_aborted(&e) => return Ok(stop.stop_exit_code()),
                Err(e) => return Err(e),
            }
        };
        if need_scope {
            let val_deps = validate_local_deps_usr(local_deps.as_deref(), uid)?;
            if opts.tablet {
                let _ = resolve_tablet_so(&exe, tablet_override.as_deref(), uid)?;
            }
            if opts.xwayland {
                let mut cpath = std::env::var_os("PATH").unwrap_or_default();
                if let Some(ref d) = val_deps {
                    let mut p = d.join("bin").into_os_string();
                    if !cpath.is_empty() {
                        p.push(":");
                        p.push(&cpath);
                    }
                    cpath = p;
                }
                ensure!(which_in_path("Xwayland", &cpath).is_some(), "missing Xwayland in PATH");
                if lazy_session {
                    ensure!(
                        which_in_path("xdotool", &cpath).is_some(),
                        "missing xdotool in PATH (required for --xwayland keyboard input)"
                    );
                }
            }
            if lazy_session {
                require_working_pidfd(&sys)?;
            }
            return supervise_scoped_launch(ScopedLaunchParams {
                exe: &exe,
                forwarded_argv,
                raw_dir: opts.directory.as_deref(),
                lazy_session,
                forward_eof: opts.exit_on_stdin_eof,
                width: opts.width,
                height: opts.height,
                tablet: opts.tablet,
                xwayland: opts.xwayland,
                max_norm: opts.memory_max.as_ref().map(|(s, _)| s.as_str()),
                max_bytes: opts.memory_max.as_ref().map(|(_, b)| *b),
                swap_norm: opts.memory_swap_max.as_ref().map(|(s, _)| s.as_str()),
                swap_bytes: opts.memory_swap_max.as_ref().map(|(_, b)| *b),
                ready_fd: ready_fd.take(),
                stop: &stop,
                sys: &sys,
                shutdown_budget: Duration::from_millis(6500),
            });
        }
    }

    // Inner or unscoped session execution.
    let mut scope_unit: Option<String> = None;
    let mut verified_scope_rel: Option<String> = None;
    let mut scope_memory_capped = false;
    if let Some(ref boot) = scope_boot {
        scope_unit = Some(boot.unit.clone());
        let (rel, eff_max, eff_swap) =
            verify_scope_limits(&boot.unit, boot.max_bytes, boot.swap_bytes, None, &sys)?;
        verified_scope_rel = Some(rel);
        if boot.max_bytes.is_some() {
            scope_memory_capped = true;
            raise_oom_score_adj(300);
            let swap_note = eff_swap.map_or(String::new(), |s| format!(", memory.swap.max={s}"));
            diag(&format!(
                "private desktop: scope {} verified (memory.max={}{swap_note})",
                boot.unit,
                eff_max.unwrap_or(0)
            ));
        }
    }

    let _ = validate_local_deps_usr(local_deps.as_deref(), uid)?;
    let tablet_so_path =
        if opts.tablet { Some(resolve_tablet_so(&exe, tablet_override.as_deref(), uid)?) } else { None };
    if lazy_session {
        require_working_pidfd(&sys)?;
    }
    if stop.is_stopping() {
        return Ok(stop.stop_exit_code());
    }

    rustix::process::umask(Mode::from_raw_mode(0o077));
    let mut mcp_stdio: Option<(OwnedFd, OwnedFd)> = None;
    if matches!(opts.mode, StartMode::Mcp { .. }) {
        let in_fd = dup_fd_cloexec(libc::STDIN_FILENO)?;
        let out_fd = dup_fd_cloexec(libc::STDOUT_FILENO)?;
        mcp_stdio = Some((in_fd, out_fd));
        redirect_stdin_to_devnull()?;
        redirect_stdout_to_stderr()?;
    }

    enum SessionResources {
        Borrowed(BorrowedDirs),
        Owned {
            session_dir: OwnedDir,
            runtime_dir: OwnedDir,
            home_dir: OwnedDir,
            control_pin: PinnedSocket,
            preview_pin: PinnedSocket,
        },
    }

    let mut fs_tracker = FsCleanupTracker::new();
    let (mut resources, control_sock, preview_sock) = if is_relay_inner {
        let boot = scope_boot.as_ref().unwrap();
        let rfd = inner_relay_sock.as_ref().unwrap().as_fd();
        let handles = match receive_relay_handles(rfd, &boot.token, &boot.unit, &stop) {
            Ok(h) => h,
            Err(e) if is_aborted(&e) => return Ok(stop.stop_exit_code()),
            Err(e) => return Err(e),
        };
        if boot.arm_eof {
            let watch = rustix::io::fcntl_dupfd_cloexec(rfd, 0).map_err(std::io::Error::from)?;
            _eof_monitor = Some(EofMonitor::spawn(watch, stop.clone())?);
        }
        if !boot.send_ready {
            inner_relay_sock = None;
        }
        let BorrowedHandles { dirs, control_sock, preview_sock } = handles;
        (SessionResources::Borrowed(dirs), control_sock, preview_sock)
    } else {
        let mut session_dir = if lazy_session {
            allocate_lazy_session_dir()?
        } else {
            open_session_dir(opts.directory.as_deref().unwrap(), true, true, true)?
        };
        let setup_res = (|| -> Result<(OwnedFd, PinnedSocket, OwnedFd, PinnedSocket, OwnedDir, OwnedDir)> {
            let (cs, cp) = bind_pinned_socket(&session_dir, "control.sock", SocketType::STREAM)?;
            let (ps, pp) = match bind_pinned_socket(&session_dir, "preview.sock", SocketType::STREAM) {
                Ok(v) => v,
                Err(e) => {
                    let mut cp = cp;
                    let _ = cp.unlink_if_same();
                    return Err(e);
                }
            };
            let (rt, home) = match allocate_runtime_and_home() {
                Ok(v) => v,
                Err(e) => {
                    let mut pp = pp;
                    let mut cp = cp;
                    let _ = pp.unlink_if_same();
                    let _ = cp.unlink_if_same();
                    return Err(e);
                }
            };
            Ok((cs, cp, ps, pp, rt, home))
        })();
        match setup_res {
            Ok((cs, cp, ps, pp, rt, home)) => (
                SessionResources::Owned {
                    session_dir,
                    runtime_dir: rt,
                    home_dir: home,
                    control_pin: cp,
                    preview_pin: pp,
                },
                cs,
                ps,
            ),
            Err(e) => {
                let _ = session_dir.remove_empty_if_created();
                return Err(e);
            }
        }
    };

    let (
        session_dir_path,
        session_dir_dev,
        session_dir_ino,
        runtime_path,
        runtime_fd_raw,
        home_path,
        control_dev,
        control_ino,
    ) = match &resources {
        SessionResources::Borrowed(b) => (
            b.session_dir.path.clone(),
            b.session_dir.dev,
            b.session_dir.ino,
            b.runtime_dir.path.clone(),
            b.runtime_dir.as_fd().unwrap().as_raw_fd(),
            b.home_dir.path.clone(),
            b.control_pin.dev,
            b.control_pin.ino,
        ),
        SessionResources::Owned { session_dir, runtime_dir, home_dir, control_pin, .. } => (
            session_dir.path.clone(),
            session_dir.dev,
            session_dir.ino,
            runtime_dir.path.clone(),
            runtime_dir.as_fd().unwrap().as_raw_fd(),
            home_dir.path.clone(),
            control_pin.dev,
            control_pin.ino,
        ),
    };

    let mut control_sock_opt = Some(control_sock);
    let mut preview_sock_opt = Some(preview_sock);

    let session_res: Result<i32> = (|| -> Result<i32> {
        if stop.is_stopping() {
            return Ok(stop.stop_exit_code());
        }
        let app_id = scope_boot.as_ref().map(|b| b.id.clone()).map(Ok).unwrap_or_else(new_app_id)?;
        let mut env = build_guest_env(
            &runtime_path,
            &home_path,
            local_deps.as_deref(),
            "bus",
            None,
            None,
            None,
            Some(&app_id),
            None,
        )?;
        let guest_path = env.get(OsStr::new("PATH")).cloned().unwrap_or_default();
        // Note: ZERO `grim` and ZERO `swaymsg` required!
        for tool in ["sway", "wtype", "dbus-daemon"] {
            ensure!(which_in_path(tool, &guest_path).is_some(), "missing {tool} in PATH");
        }
        if opts.xwayland {
            ensure!(which_in_path("Xwayland", &guest_path).is_some(), "missing Xwayland in PATH");
            if lazy_session {
                ensure!(
                    which_in_path("xdotool", &guest_path).is_some(),
                    "missing xdotool in PATH (required for --xwayland keyboard input)"
                );
            }
        }

        let config_path = runtime_path.join("sway.conf");
        fs::write(
            &config_path,
            format!(
                "xwayland {}\nswaybg_command -\ndefault_border none\noutput HEADLESS-1 mode {}x{} pos 0 0 scale 1\n",
                if opts.xwayland { "force" } else { "disable" },
                opts.width,
                opts.height,
            ),
        )?;

        let mut sway_grp: Option<ManagedGroup> = None;
        let mut bus_grp: Option<ManagedGroup> = None;
        let mut app_grp: Option<ManagedGroup> = None;
        let mut preview_srv: Option<PreviewServer> = None;
        let mut registered_runs = lazy_session.then(RegisteredRuns::new);
        let session_min_starttime = if lazy_session {
            read_bounded(&sys.proc_root.join("self/stat"), 16384, false)
                .ok()
                .flatten()
                .and_then(|b| parse_stat(&b))
                .map(|s| s.starttime)
        } else {
            None
        };

        let inner_run: Result<i32> = (|| -> Result<i32> {
            if stop.is_stopping() {
                return Ok(stop.stop_exit_code());
            }
            let sway_bin = which_in_path("sway", &guest_path).context("missing sway in PATH")?;
            let sway_argv = match sway_launch_argv(&sway_bin, &env, uid, opts.tablet || lazy_session, &stop) {
                Ok(a) => a,
                Err(e) if is_aborted(&e) => return Ok(stop.stop_exit_code()),
                Err(e) => return Err(e),
            };

            let mut tablet_dev: Option<Tablet> = None;
            let mut full_sway_argv = sway_argv;
            full_sway_argv.push("-c".into());
            full_sway_argv.push(config_path.as_os_str().to_owned());

            if let Some(ref helper) = tablet_so_path {
                let helper_s = helper.to_str().context("non-UTF-8 tablet.so path")?;
                let preload_path = if is_safe_path_str(helper_s) {
                    helper.clone()
                } else {
                    let rt_fd = unsafe { BorrowedFd::borrow_raw(runtime_fd_raw) };
                    symlinkat(helper, rt_fd, "tablet.so")
                        .map_err(std::io::Error::from)
                        .context("create runtime tablet.so alias")?;
                    runtime_path.join("tablet.so")
                };
                let (channel, child_ch) =
                    socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None)
                        .map_err(std::io::Error::from)
                        .context("create tablet socketpair")?;
                let mut sway_env = env.clone();
                sway_env.insert("LD_PRELOAD".into(), preload_path.into_os_string());
                sway_env.insert("KMSCUA_TABLET_FD".into(), "3".into());
                sway_grp = Some(spawn_group(
                    &full_sway_argv,
                    &sway_env,
                    stop.saved_child_mask(),
                    Some(child_ch.as_raw_fd()),
                )?);
                drop(child_ch);
                if stop.is_stopping() {
                    return Ok(stop.stop_exit_code());
                }
                match Tablet::wait_ready(channel, opts.width, opts.height, &stop) {
                    Ok(t) => tablet_dev = Some(t),
                    Err(_) if stop.is_stopping() => return Ok(stop.stop_exit_code()),
                    Err(e) => return Err(e),
                }
            } else {
                sway_grp = Some(spawn_group(&full_sway_argv, &env, stop.saved_child_mask(), None)?);
            }

            if stop.is_stopping() {
                return Ok(stop.stop_exit_code());
            }
            let sway_pid = sway_grp.as_ref().unwrap().pid();
            let ipc_path = runtime_path.join(format!("sway-ipc.{uid}.{sway_pid}.sock"));
            let bus_cfg = runtime_path.join("bus.conf");
            let dbus_addr = env
                .get(OsStr::new("DBUS_SESSION_BUS_ADDRESS"))
                .and_then(|v| v.to_str())
                .context("missing DBUS_SESSION_BUS_ADDRESS")?;
            fs::write(&bus_cfg, dbus_config(dbus_addr))?;
            bus_grp = Some(spawn_group(
                &[
                    OsString::from("dbus-daemon"),
                    OsString::from("--nofork"),
                    OsString::from(format!("--config-file={}", bus_cfg.display())),
                ],
                &env,
                stop.saved_child_mask(),
                None,
            )?);

            let startup_deadline = Instant::now() + Duration::from_secs(8);
            let mut found_display: Option<PathBuf> = None;
            while Instant::now() < startup_deadline {
                if stop.is_stopping() {
                    return Ok(stop.stop_exit_code());
                }
                if sway_grp.as_mut().unwrap().exited_status().is_some()
                    || bus_grp.as_mut().unwrap().exited_status().is_some()
                {
                    bail!("private compositor or session bus failed at startup");
                }
                let mut displays = Vec::new();
                if let Ok(rd) = fs::read_dir(&runtime_path) {
                    for ent in rd.flatten() {
                        let name = ent.file_name();
                        if name.to_str().is_some_and(|s| s.starts_with("wayland-")) {
                            if let Ok(m) = ent.metadata() {
                                if m.file_type().is_socket() {
                                    displays.push(ent.path());
                                }
                            }
                        }
                    }
                }
                let ipc_ready = fs::metadata(&ipc_path).is_ok_and(|m| m.file_type().is_socket());
                let bus_ready =
                    fs::metadata(runtime_path.join("bus")).is_ok_and(|m| m.file_type().is_socket());
                if displays.len() == 1 && ipc_ready && bus_ready {
                    let check_dl = startup_deadline.min(Instant::now() + Duration::from_millis(500));
                    match check_geometry(&ipc_path, opts.width, opts.height, check_dl, &stop) {
                        Ok(()) => {
                            found_display = Some(displays.remove(0));
                            break;
                        }
                        Err(_) if stop.is_stopping() => return Ok(stop.stop_exit_code()),
                        Err(_) => {}
                    }
                }
                let step = startup_deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20))
                    .max(Duration::from_millis(5));
                if stop.wait_interruptible(step).is_err() {
                    return Ok(stop.stop_exit_code());
                }
            }
            let Some(wayland_display) = found_display else {
                if stop.is_stopping() {
                    return Ok(stop.stop_exit_code());
                }
                bail!("private compositor startup timeout");
            };

            env.insert("SWAYSOCK".into(), ipc_path.as_os_str().to_owned());
            env.insert("WAYLAND_DISPLAY".into(), wayland_display.as_os_str().to_owned());

            let pointer =
                match Pointer::connect(wayland_display.clone(), opts.width, opts.height, stop.clone()) {
                    Ok(p) => p,
                    Err(_) if stop.is_stopping() => return Ok(stop.stop_exit_code()),
                    Err(e) => return Err(e),
                };

            let mut x11_display: Option<String> = None;
            if opts.xwayland {
                let disp = match xwayland_display(&ipc_path, &runtime_path, &stop) {
                    Ok(d) => d,
                    Err(e) if is_aborted(&e) || stop.is_stopping() => return Ok(stop.stop_exit_code()),
                    Err(e) => return Err(e),
                };
                env.insert("DISPLAY".into(), disp.clone().into());
                x11_display = Some(disp);
                if let Some(xdotool_bin) = which_in_path("xdotool", &guest_path) {
                    let argv = vec![xdotool_bin.into_os_string(), "keyup".into(), "Shift_L".into()];
                    if let Err(e) = run_interruptible(&argv, &env, None, Duration::from_secs(5), Some(&stop))
                    {
                        if is_aborted(&e) || stop.is_stopping() {
                            return Ok(stop.stop_exit_code());
                        }
                        return Err(e);
                    }
                }
                env.remove(OsStr::new("GDK_BACKEND"));
                env.remove(OsStr::new("QT_QPA_PLATFORM"));
                env.remove(OsStr::new("MOZ_ENABLE_WAYLAND"));
            }

            if stop.is_stopping() {
                return Ok(stop.stop_exit_code());
            }

            let mut app_env_payload = serde_json::to_vec(&json!({
                "v": 1,
                "id": app_id,
                "runtime": runtime_path.to_str().context("non-UTF-8 runtime path")?,
                "home": home_path.to_str().context("non-UTF-8 home path")?,
                "wayland": wayland_display.file_name().and_then(OsStr::to_str).context("wayland name")?,
                "sway": ipc_path.file_name().and_then(OsStr::to_str).context("sway name")?,
                "dbus": "bus",
                "display": x11_display,
                "scope": scope_unit,
            }))?;
            app_env_payload.push(b'\n');

            // Call `listen()` HERE (in the scoped inner host) so `SO_PEERCRED` matches this process.
            let prev_sock = preview_sock_opt.take().unwrap();
            listen(&prev_sock, 2).map_err(std::io::Error::from).context("listen preview.sock")?;
            preview_srv =
                Some(PreviewServer::start(prev_sock, wayland_display.clone(), opts.width, opts.height)?);

            let ctrl_sock = control_sock_opt.take().unwrap();
            listen(&ctrl_sock, 8).map_err(std::io::Error::from).context("listen control.sock")?;

            if stop.is_stopping() {
                return Ok(stop.stop_exit_code());
            }

            if lazy_session {
                let dummy_dir = OwnedDir {
                    path: session_dir_path.clone(),
                    fd: None,
                    dev: session_dir_dev,
                    ino: session_dir_ino,
                    created: false,
                    locked: false,
                };
                let ready_line = build_ready_line(
                    &dummy_dir,
                    control_dev,
                    control_ino,
                    opts.width,
                    opts.height,
                    opts.tablet,
                    opts.xwayland,
                )?;
                if is_relay_inner && scope_boot.as_ref().is_some_and(|b| b.send_ready) {
                    let rfd = inner_relay_sock.as_ref().unwrap().as_fd();
                    match send_seqpacket_interruptible(
                        rfd,
                        &ready_line,
                        Instant::now() + Duration::from_secs(3),
                        &stop,
                        "lazy readiness record",
                    ) {
                        Ok(()) => {}
                        Err(e) if is_aborted(&e) => return Ok(stop.stop_exit_code()),
                        Err(e) => return Err(e),
                    }
                } else if let Some(rfd) = ready_fd.take() {
                    if !write_ready_and_close(rfd, &ready_line)? {
                        stop.record_eof();
                        return Ok(stop.stop_exit_code());
                    }
                }
            }

            match &opts.mode {
                StartMode::Mcp { cua, max_side } => {
                    let (in_fd, out_fd) = mcp_stdio.take().unwrap();
                    let mut cua_env = EnvMap::new();
                    for k in ["PATH", "USER", "LANG", "LC_ALL", "TZ", "RUST_LOG"] {
                        if let Some(v) = std::env::var_os(k) {
                            cua_env.insert(OsString::from(k), v);
                        }
                    }
                    cua_env.insert("HOME".into(), home_path.as_os_str().to_owned());
                    cua_env.insert("XDG_RUNTIME_DIR".into(), runtime_path.as_os_str().to_owned());
                    let mut cmd = Command::new(cua);
                    cmd.args(["--private"]).arg(&session_dir_path).arg("mcp");
                    if let Some(ms) = max_side {
                        cmd.args(["--max-side", &ms.to_string()]);
                    }
                    cmd.env_clear()
                        .envs(cua_env.iter())
                        .stdin(Stdio::from(in_fd))
                        .stdout(Stdio::from(out_fd))
                        .stderr(Stdio::inherit());
                    configure_child_pre_exec(&mut cmd, stop.saved_child_mask(), true, None);
                    let child = cmd.spawn().with_context(|| format!("spawn {}", cua.display()))?;
                    app_grp = Some(ManagedGroup::from_pid(child.id() as i32));
                }
                StartMode::Program(prog_argv) => {
                    let mut app_env = env.clone();
                    app_env.insert("KMSCUA_APP_ID".into(), app_id.clone().into());
                    app_grp = Some(spawn_group(prog_argv, &app_env, stop.saved_child_mask(), None)?);
                }
                StartMode::Idle | StartMode::Lazy => {}
            }

            let exit_rc = serve(ServeParams {
                listener_fd: ctrl_sock,
                env: &env,
                wayland_display: &wayland_display,
                swaysock: &ipc_path,
                sway: sway_grp.as_mut().unwrap(),
                bus: bus_grp.as_mut().unwrap(),
                owner: &mut app_grp,
                width: opts.width,
                height: opts.height,
                tablet: tablet_dev.as_ref(),
                pointer: &pointer,
                app_env_payload: &app_env_payload,
                stop: &stop,
                app_id: &app_id,
                lazy_session,
                memory_capped: scope_memory_capped,
                registered_runs: registered_runs.as_mut(),
                scope_unit: verified_scope_rel.as_deref(),
                sys: &sys,
            })?;
            Ok(exit_rc)
        })();

        // Deterministic teardown sequence.
        ready_fd = None;
        drop(mcp_stdio);
        drop(control_sock_opt.take());
        drop(preview_sock_opt.take());
        let td = Instant::now() + Duration::from_secs(6);
        let mut cleanup_ok = true;
        if let Some(ref mut ps) = preview_srv {
            if !ps.stop(td.min(Instant::now() + Duration::from_millis(1500))) {
                cleanup_ok = false;
            }
        }
        if let Some(ref mut app) = app_grp {
            let grace = if matches!(opts.mode, StartMode::Mcp { .. }) {
                Duration::from_millis(1500)
            } else {
                Duration::from_secs(1)
            };
            if !stop_managed_groups(&mut [app], grace, td) || app.lost_ownership {
                cleanup_ok = false;
            }
        }
        if let Some(ref mut regs) = registered_runs {
            if !regs.stop_all(
                Duration::from_millis(800),
                td.min(Instant::now() + Duration::from_millis(1600)),
                &sys,
            ) {
                cleanup_ok = false;
            }
            regs.close_all();
        }
        let mut excl_sway_bus = HashSet::new();
        if let Some(ref g) = sway_grp {
            excl_sway_bus.insert(g.pid());
        }
        if let Some(ref g) = bus_grp {
            excl_sway_bus.insert(g.pid());
        }
        if !sweep_session_orphans(
            &app_id,
            &runtime_path,
            &excl_sway_bus,
            Some(&excl_sway_bus),
            session_min_starttime,
            verified_scope_rel.as_deref(),
            Duration::from_millis(800),
            td.min(Instant::now() + Duration::from_millis(1800)),
            &sys,
            lazy_session,
        ) {
            cleanup_ok = false;
        }
        {
            let mut sb: Vec<&mut ManagedGroup> = Vec::new();
            if let Some(ref mut g) = sway_grp {
                sb.push(g);
            }
            if let Some(ref mut g) = bus_grp {
                sb.push(g);
            }
            if !stop_managed_groups(&mut sb, Duration::from_millis(800), td) {
                cleanup_ok = false;
            }
        }
        if !sweep_session_orphans(
            &app_id,
            &runtime_path,
            &HashSet::new(),
            None,
            session_min_starttime,
            verified_scope_rel.as_deref(),
            Duration::from_millis(200),
            td.min(Instant::now() + Duration::from_millis(800)),
            &sys,
            lazy_session,
        ) {
            cleanup_ok = false;
        }

        match inner_run {
            Ok(mut rc) => {
                if !cleanup_ok {
                    bail!("incomplete private desktop process cleanup");
                }
                if let Some(ref app) = app_grp {
                    if !stop.is_stopping() {
                        if let Some(app_rc) = app.reaped_code {
                            rc = app_rc;
                        }
                    }
                }
                Ok(rc)
            }
            Err(e) => {
                if !cleanup_ok {
                    diag("private desktop: process cleanup incomplete after failure");
                }
                Err(e)
            }
        }
    })();

    // Clean up filesystem handles (outer-dead takeover if borrowed; tracked removal if owned).
    drop(inner_relay_sock);
    match &mut resources {
        SessionResources::Borrowed(h) => {
            cleanup_borrowed_if_outer_dead(h);
        }
        SessionResources::Owned { session_dir, runtime_dir, home_dir, control_pin, preview_pin } => {
            fs_tracker.track("home_dir", home_dir.remove_tree_if_same());
            fs_tracker.track("runtime_dir", runtime_dir.remove_tree_if_same());
            fs_tracker.track("preview.sock", preview_pin.unlink_if_same());
            fs_tracker.track("control.sock", control_pin.unlink_if_same());
            fs_tracker.track("session_dir", session_dir.remove_empty_if_created());
        }
    }

    let mut final_res = session_res;
    if let Err(fs_err) = fs_tracker.finish(lazy_session, final_res.is_err()) {
        if final_res.is_ok() {
            final_res = Err(fs_err);
        }
    }
    final_res
}

fn read_control_reply(
    stream: &UnixStream,
    limit: Option<usize>,
    deadline: Instant,
) -> Result<(Option<u8>, Vec<u8>)> {
    let raw =
        recv_until_eof_or_limit(stream.as_fd(), limit.map(|l| l.saturating_add(1)), deadline, None, false)?;
    if let Some((&first, rest)) = raw.split_first() {
        Ok((Some(first), rest.to_vec()))
    } else {
        Ok((None, Vec::new()))
    }
}

fn send_control_request(
    pin: &PinnedSocket,
    args: &[String],
    timeout: Duration,
    max_bytes: Option<usize>,
) -> Result<(Vec<u8>, i32)> {
    let deadline = Instant::now() + timeout;
    let connect_timeout = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(200));
    let (stream, peer_pid) = pin.connect(connect_timeout)?;
    let req = serde_json::to_vec(args)?;
    sendall_bounded(stream.as_fd(), &req, deadline, None, "private control")?;
    stream.shutdown(Shutdown::Write)?;
    let (status, body) = read_control_reply(&stream, max_bytes, deadline)?;
    pin.require_match("private session replaced")?;
    if status != Some(b'+') {
        let msg = String::from_utf8_lossy(&body).trim().to_owned();
        if msg.is_empty() {
            bail!("private desktop disconnected");
        }
        bail!("{msg}");
    }
    Ok((body, peer_pid))
}

fn register_launch(
    pin: &PinnedSocket,
    app_id: &str,
    expected_peer_pid: i32,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let (stream, peer_pid) = pin.connect(timeout.max(Duration::from_millis(200)))?;
    ensure!(peer_pid == expected_peer_pid, "private desktop peer changed during launch preparation");
    let mut req = serde_json::to_vec(&["register-run", app_id])?;
    req.push(b'\n');
    sendall_bounded(stream.as_fd(), &req, deadline, None, "register-run")?;
    let line = readline_bounded(stream.as_fd(), 128, deadline, None)?;
    if line.starts_with(b"-") {
        let msg = String::from_utf8_lossy(&line[1..]).trim().to_owned();
        bail!("{}", if msg.is_empty() { "launch registration refused" } else { &msg });
    }
    ensure!(
        line.starts_with(b"?") && line.ends_with(b"\n") && line.len() >= 18,
        "invalid launch registration challenge from private desktop"
    );
    sendall_bounded(stream.as_fd(), &line[1..], deadline, None, "register-run nonce")?;
    stream.shutdown(Shutdown::Write)?;
    let (status, body) = read_control_reply(&stream, Some(64), deadline)?;
    pin.require_match("private session replaced")?;
    if status != Some(b'+') || body != b"OK\n" {
        let msg = String::from_utf8_lossy(&body).trim().to_owned();
        bail!("{}", if msg.is_empty() { "launch registration refused" } else { &msg });
    }
    Ok(())
}

/// Validate session dir + `app-env` v1, join active scope, optionally complete `register-run`,
/// and `exec` `argv` locally in the caller's cwd with a sanitized guest environment.
pub fn run(dir: &Path, argv: &[OsString]) -> Result<i32> {
    ensure!(
        !argv.is_empty() && !argv[0].is_empty(),
        "usage: cua private run SESSION-DIR -- PROGRAM [ARG...]"
    );
    let exe = VerifiedExe::verify_current().ok();
    let local_deps = exe.as_ref().and_then(resolve_checkout_local_deps);
    let sys = SysEnv::default();

    let guest_env = {
        let mut session_dir = open_session_dir(dir, false, false, true)?;
        let mut pin = open_pinned_socket(&session_dir, "control.sock")?;
        let (raw_reply, peer_pid) = send_control_request(
            &pin,
            &["app-env".to_owned()],
            Duration::from_secs(5),
            Some(MAX_APP_ENV_BYTES),
        )?;
        let info = validate_app_env(&raw_reply)?;
        let (raw_info, info_peer) =
            send_control_request(&pin, &["info".to_owned()], Duration::from_secs(5), Some(1024))?;
        ensure!(info_peer == peer_pid, "private desktop peer changed during launch preparation");
        let srv_info: Value = serde_json::from_slice(&raw_info).context("invalid info response")?;
        let srv_obj = srv_info.as_object().context("invalid info response")?;
        let register_run_flag = srv_obj.get("register_run").and_then(Value::as_bool) == Some(true);
        let raw_mem_capped: Option<bool> = match srv_obj.get("memory_capped") {
            Some(v) => Some(v.as_bool().context("invalid info memory_capped flag")?),
            None => {
                if register_run_flag {
                    None
                } else {
                    Some(true)
                }
            }
        };
        if let Some(ref sc) = info.scope {
            join_verified_scope(sc, peer_pid, &pin, raw_mem_capped, &sys)?;
        }
        let guest_env = build_guest_env(
            &info.runtime,
            &info.home,
            local_deps.as_deref(),
            &info.dbus,
            Some(&info.runtime.join(&info.wayland)),
            Some(&info.runtime.join(&info.sway)),
            info.display.as_deref(),
            Some(&info.id),
            None,
        )?;
        if register_run_flag {
            register_launch(&pin, &info.id, peer_pid, Duration::from_secs(5))?;
        }
        pin.require_match("private session replaced")?;
        pin.close();
        session_dir.close();
        guest_env
    };

    // Resolve bare program names explicitly against guest PATH before `CommandExt::exec`.
    let prog = &argv[0];
    let resolved_prog = if !prog.as_bytes().contains(&b'/') {
        let prog_s = prog.to_str().context("program name is not valid UTF-8")?;
        let gpath = guest_env.get(OsStr::new("PATH")).map(OsString::as_os_str).unwrap_or_default();
        which_in_path(prog_s, gpath)
            .map(PathBuf::into_os_string)
            .with_context(|| format!("program not found in guest PATH: {prog_s}"))?
    } else {
        prog.clone()
    };

    let mut cmd = Command::new(&resolved_prog);
    cmd.arg0(prog).args(&argv[1..]).env_clear().envs(guest_env.iter());
    let err = cmd.exec();
    Err(err).with_context(|| format!("exec {}", Path::new(prog).display()))
}

/// Send a control command to `DIR/control.sock` (`cua private control DIR VERB [ARGS...]`).
pub fn control(dir: &Path, args: &[OsString]) -> Result<i32> {
    ensure!(!args.is_empty(), "usage: cua private control SESSION-DIR VERB [ARGS...]");
    if args[0] == OsStr::new("run") {
        ensure!(
            args.len() >= 3 && args[1] == OsStr::new("--"),
            "usage: cua private control SESSION-DIR run -- PROGRAM [ARG...]"
        );
        return run(dir, &args[2..]);
    }

    let mut str_args: Vec<String> = Vec::with_capacity(args.len());
    for a in args {
        str_args.push(a.to_str().context("control arguments must be valid UTF-8")?.to_owned());
    }

    if str_args == ["type-stdin"]
        || (str_args.len() == 3 && str_args[0] == "guard" && str_args[2] == "type-stdin")
    {
        let mut buf = Vec::new();
        std::io::stdin().take(65537 * 4).read_to_end(&mut buf).context("read stdin for type-stdin")?;
        let full = String::from_utf8(buf).context("type-stdin input must be valid UTF-8")?;
        let text: String = full.chars().take(65537).collect();
        str_args.pop();
        str_args.push("type".to_owned());
        str_args.push(text);
    }

    if str_args == ["wait"] {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let attempt = (|| -> Result<Vec<u8>> {
                let session_dir = open_session_dir(dir, false, false, true)?;
                let pin = open_pinned_socket(&session_dir, "control.sock")?;
                let left = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(5))
                    .max(Duration::from_millis(500));
                let (out, _) = send_control_request(&pin, &["info".to_owned()], left, None)?;
                Ok(out)
            })();
            match attempt {
                Ok(out) => {
                    std::io::stdout().write_all(&out)?;
                    std::io::stdout().flush()?;
                    return Ok(0);
                }
                Err(e) => {
                    let retryable = e.chain().any(|c| {
                        c.downcast_ref::<std::io::Error>().is_some_and(|ioe| {
                            matches!(ioe.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused)
                        })
                    });
                    if retryable && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(25));
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }

    let session_dir = open_session_dir(dir, false, false, true)?;
    let pin = open_pinned_socket(&session_dir, "control.sock")?;
    let (out, _) = send_control_request(&pin, &str_args, Duration::from_secs(20), None)?;
    std::io::stdout().write_all(&out)?;
    std::io::stdout().flush()?;
    Ok(0)
}
