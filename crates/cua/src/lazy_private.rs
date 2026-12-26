use std::ffi::OsStr;
use std::io::{BufRead, BufReader, ErrorKind};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use kmscua::{Reply, Request};
use kmscua_desktop::{
    backend::Endpoint,
    handedness::Handedness,
    private_desktop::{read_bounded_ready_line, ExpectedPrivateSession, PrivateDesktop},
    Backend,
};
use serde::Deserialize;
use serde_json::{json, Value};

const DEFAULT_SIZE: &str = "1280x720";
const MAX_MEM_LIMIT_BYTES: u64 = 1024_u64 << 30;
const MAX_READY_BYTES: usize = 4096;
const MAX_STDERR_TAIL_BYTES: usize = 8192;
const DEFAULT_LAUNCH_TIMEOUT: Duration = Duration::from_secs(45);
const DEFAULT_SHUTDOWN_BUDGET: Duration = Duration::from_secs(20);
const WORKER_POLL_SLICE: Duration = Duration::from_millis(25);

pub fn posix_shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn parse_lazy_size(raw: Option<&str>) -> Result<(String, u32, u32)> {
    let text = raw.unwrap_or(DEFAULT_SIZE);
    let mut parts = text.split(['x', 'X']);
    let (Some(w_str), Some(h_str), None) = (parts.next(), parts.next(), parts.next()) else {
        bail!("expected --size WIDTHxHEIGHT (two ASCII decimal integers)");
    };
    ensure!(
        !w_str.is_empty()
            && !h_str.is_empty()
            && w_str.bytes().all(|b| b.is_ascii_digit())
            && h_str.bytes().all(|b| b.is_ascii_digit()),
        "expected --size WIDTHxHEIGHT (two ASCII decimal integers)"
    );
    let width: u32 = w_str.parse().context("invalid --size width")?;
    let height: u32 = h_str.parse().context("invalid --size height")?;
    ensure!(
        (160..=4096).contains(&width) && (120..=4096).contains(&height),
        "size {width}x{height} outside 160x120..4096x4096"
    );
    Ok((format!("{width}x{height}"), width, height))
}

pub fn parse_memory_cap(raw: &str, allow_zero: bool) -> Result<(String, u64)> {
    if allow_zero && raw == "0" {
        return Ok(("0".into(), 0));
    }
    let bytes = raw.as_bytes();
    let allowed_desc =
        if allow_zero { "0 or positive integer with M or G" } else { "positive integer with M or G" };
    ensure!(bytes.len() >= 2, "invalid memory limit {raw:?} (expected {allowed_desc})");
    let (&unit_byte, num_bytes) = bytes.split_last().unwrap();
    let scale = match unit_byte {
        b'M' => 1_u64 << 20,
        b'G' => 1_u64 << 30,
        _ => bail!("invalid memory limit {raw:?} (expected {allowed_desc})"),
    };
    ensure!(
        matches!(num_bytes.first(), Some(b'1'..=b'9')) && num_bytes.iter().all(|b| b.is_ascii_digit()),
        "invalid memory limit {raw:?} (expected {allowed_desc})"
    );
    let num_str = std::str::from_utf8(num_bytes).unwrap();
    let count: u64 = num_str.parse().with_context(|| format!("memory limit out of range: {raw:?}"))?;
    let total = count.checked_mul(scale).with_context(|| format!("memory limit out of range: {raw:?}"))?;
    ensure!(total > 0 && total <= MAX_MEM_LIMIT_BYTES, "memory limit out of range: {raw:?}");
    let unit_ch = char::from(unit_byte);
    Ok((format!("{count}{unit_ch}"), total))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LazyPrivateConfig {
    pub size: String,
    pub width: u32,
    pub height: u32,
    pub xwayland: bool,
    pub tablet: bool,
    pub memory_max: Option<String>,
    pub memory_swap_max: Option<String>,
    pub launch_timeout: Duration,
    pub shutdown_budget: Duration,
    pub libdir_override: Option<std::ffi::OsString>,
}

impl LazyPrivateConfig {
    pub fn from_cli(
        size: Option<&str>,
        xwayland: bool,
        tablet: bool,
        memory_max: Option<&str>,
        memory_swap_max: Option<&str>,
    ) -> Result<Self> {
        ensure!(
            !(memory_swap_max.is_some() && memory_max.is_none()),
            "--memory-swap-max requires --memory-max"
        );
        let (norm_size, width, height) = parse_lazy_size(size)?;
        let norm_max = match memory_max {
            Some(m) => Some(parse_memory_cap(m, false)?.0),
            None => None,
        };
        let norm_swap = match memory_swap_max {
            Some(s) => Some(parse_memory_cap(s, true)?.0),
            None => None,
        };
        Ok(Self {
            size: norm_size,
            width,
            height,
            xwayland,
            tablet,
            memory_max: norm_max,
            memory_swap_max: norm_swap,
            launch_timeout: DEFAULT_LAUNCH_TIMEOUT,
            shutdown_budget: DEFAULT_SHUTDOWN_BUDGET,
            libdir_override: None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedHelperDir {
    pub dir: PathBuf,
    pub start_path: PathBuf,
    pub control_path: PathBuf,
    pub control_str: String,
}

fn check_clean_utf8_path(path: &Path, label: &str) -> Result<String> {
    let Some(text) = path.to_str() else {
        bail!("{label} path is not valid UTF-8");
    };
    ensure!(!text.is_empty(), "{label} path cannot be empty");
    ensure!(!text.chars().any(|c| c.is_control()), "{label} path contains control characters");
    Ok(text.to_owned())
}

fn is_system_install_path(dir: &Path) -> bool {
    let mut comps = dir.components();
    if !matches!(comps.next(), Some(Component::RootDir)) {
        return false;
    }
    let Some(Component::Normal(first)) = comps.next() else {
        return false;
    };
    matches!(first.to_str(), Some("usr" | "lib" | "lib64" | "bin" | "sbin" | "opt" | "etc"))
}

fn validate_dir_components(
    dir: &Path,
    uid: u32,
    require_non_writable_leaf: bool,
    label: &str,
) -> Result<(PathBuf, std::fs::Metadata)> {
    let _ = check_clean_utf8_path(dir, label)?;
    ensure!(dir.is_absolute(), "{label} must be an absolute path: {}", dir.display());
    for comp in dir.components() {
        ensure!(
            !matches!(comp, Component::ParentDir),
            "dot-dot traversal refused in {label} {}",
            dir.display()
        );
    }
    let comps: Vec<_> =
        dir.components().filter(|c| !matches!(c, Component::RootDir | Component::CurDir)).collect();
    ensure!(!comps.is_empty(), "{label} cannot be filesystem root");
    let mut cur = PathBuf::from("/");
    let mut leaf_meta = None;
    for (idx, comp) in comps.iter().enumerate() {
        cur.push(comp.as_os_str());
        let is_leaf = idx + 1 == comps.len();
        let meta =
            cur.symlink_metadata().with_context(|| format!("inspect {label} component {}", cur.display()))?;
        ensure!(!meta.file_type().is_symlink(), "symlink component refused in {label}: {}", cur.display());
        ensure!(meta.is_dir(), "expected a directory in {label}: {}", cur.display());
        ensure!(
            meta.uid() == 0 || meta.uid() == uid,
            "untrusted owner (uid {}) on {label} component {}",
            meta.uid(),
            cur.display()
        );
        if is_leaf && require_non_writable_leaf {
            ensure!(
                (meta.mode() & 0o022) == 0,
                "group/world-writable {label} directory refused: {}",
                cur.display()
            );
        } else {
            ensure!(
                (meta.mode() & 0o022) == 0 || (meta.mode() & 0o1000) != 0,
                "writable non-sticky ancestor refused in {label}: {}",
                cur.display()
            );
        }
        if is_leaf {
            leaf_meta = Some(meta);
        }
    }
    Ok((cur, leaf_meta.unwrap()))
}

fn check_owner(meta: &std::fs::Metadata, uid: u32, require_root: bool, path: &Path) -> Result<()> {
    if require_root {
        ensure!(
            meta.uid() == 0,
            "system helper path must be owned by root (found uid {}): {}",
            meta.uid(),
            path.display()
        );
    } else {
        ensure!(
            meta.uid() == 0 || meta.uid() == uid,
            "untrusted owner (uid {}) on helper path {}",
            meta.uid(),
            path.display()
        );
    }
    Ok(())
}

pub fn validate_helper_dir(raw_dir: &Path, uid: u32, tablet: bool) -> Result<ValidatedHelperDir> {
    let (dir, leaf_meta) = validate_dir_components(raw_dir, uid, true, "private-desktop helper")?;
    let require_root = is_system_install_path(&dir) || (uid != 0 && leaf_meta.uid() == 0);
    check_owner(&leaf_meta, uid, require_root, &dir)?;

    for exe_name in ["start", "control"] {
        let p = dir.join(exe_name);
        let _ = check_clean_utf8_path(&p, exe_name)?;
        let meta = p
            .symlink_metadata()
            .with_context(|| format!("missing required private-desktop helper {}", p.display()))?;
        ensure!(!meta.file_type().is_symlink(), "symlink refused on helper executable {}", p.display());
        ensure!(meta.is_file(), "expected regular file for helper executable {}", p.display());
        check_owner(&meta, uid, require_root, &p)?;
        ensure!((meta.mode() & 0o022) == 0, "writable helper executable refused: {}", p.display());
        ensure!((meta.mode() & 0o111) != 0, "helper is not executable: {}", p.display());
    }

    for mod_name in ["session.py", "pointer.py", "tablet.py"] {
        let p = dir.join(mod_name);
        let _ = check_clean_utf8_path(&p, mod_name)?;
        let meta = p
            .symlink_metadata()
            .with_context(|| format!("missing required private-desktop module {}", p.display()))?;
        ensure!(!meta.file_type().is_symlink(), "symlink refused on helper module {}", p.display());
        ensure!(meta.is_file(), "expected regular file for helper module {}", p.display());
        check_owner(&meta, uid, require_root, &p)?;
        ensure!((meta.mode() & 0o022) == 0, "writable helper module refused: {}", p.display());
        ensure!((meta.mode() & 0o400) != 0, "unreadable helper module: {}", p.display());
    }

    let deps_dir = dir.join(".deps");
    match deps_dir.symlink_metadata() {
        Ok(deps_meta) => {
            ensure!(
                !deps_meta.file_type().is_symlink() && deps_meta.is_dir(),
                "unsafe .deps entry at {}",
                deps_dir.display()
            );
            check_owner(&deps_meta, uid, require_root, &deps_dir)?;
            ensure!(
                (deps_meta.mode() & 0o022) == 0,
                "writable .deps directory refused: {}",
                deps_dir.display()
            );

            let deps_usr = deps_dir.join("usr");
            match deps_usr.symlink_metadata() {
                Ok(usr_lmeta) => {
                    check_owner(&usr_lmeta, uid, require_root, &deps_usr)?;
                    ensure!(
                        usr_lmeta.file_type().is_symlink() || usr_lmeta.is_dir(),
                        "unsafe .deps/usr entry at {}",
                        deps_usr.display()
                    );
                    let real_usr = std::fs::canonicalize(&deps_usr)
                        .with_context(|| format!("canonicalize {}", deps_usr.display()))?;
                    let (_, real_usr_meta) =
                        validate_dir_components(&real_usr, uid, true, "private-desktop .deps/usr")?;
                    check_owner(&real_usr_meta, uid, require_root, &real_usr)?;
                    for sub in ["bin", "lib"] {
                        let sub_p = real_usr.join(sub);
                        match sub_p.symlink_metadata() {
                            Ok(sub_meta) => {
                                ensure!(
                                    !sub_meta.file_type().is_symlink() && sub_meta.is_dir(),
                                    "unsafe .deps/usr/{sub} entry at {}",
                                    sub_p.display()
                                );
                                check_owner(&sub_meta, uid, require_root, &sub_p)?;
                                ensure!(
                                    (sub_meta.mode() & 0o022) == 0,
                                    "writable .deps/usr/{sub} refused: {}",
                                    sub_p.display()
                                );
                                validate_deps_subtree_entries(&sub_p, uid, require_root)?;
                            }
                            Err(e) if e.kind() == ErrorKind::NotFound => {}
                            Err(e) => return Err(e).with_context(|| format!("inspect {}", sub_p.display())),
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("inspect {}", deps_usr.display())),
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("inspect {}", deps_dir.display())),
    }

    if tablet {
        let tablet_so = deps_dir.join("tablet.so");
        let meta = tablet_so.symlink_metadata().with_context(|| {
            format!(
                "missing private tablet preload helper at {} (build with private-desktop/build-tablet or install.sh --with-tablet)",
                tablet_so.display()
            )
        })?;
        ensure!(
            !meta.file_type().is_symlink() && meta.is_file(),
            "tablet preload helper must be a regular file (no symlinks): {}",
            tablet_so.display()
        );
        check_owner(&meta, uid, require_root, &tablet_so)?;
        ensure!(
            (meta.mode() & 0o022) == 0,
            "writable tablet preload helper refused: {}",
            tablet_so.display()
        );
    }

    let start_path = dir.join("start");
    let control_path = dir.join("control");
    let control_str = check_clean_utf8_path(&control_path, "control")?;
    Ok(ValidatedHelperDir { dir, start_path, control_path, control_str })
}

fn validate_deps_subtree_entries(sub_p: &Path, uid: u32, require_root: bool) -> Result<()> {
    let mut stack = vec![sub_p.to_path_buf()];
    while let Some(cur_dir) = stack.pop() {
        let rd = std::fs::read_dir(&cur_dir)
            .with_context(|| format!("read helper .deps directory {}", cur_dir.display()))?;
        for entry in rd {
            let entry =
                entry.with_context(|| format!("inspect entry in helper .deps {}", cur_dir.display()))?;
            let p = entry.path();
            let lmeta = p.symlink_metadata().with_context(|| format!("stat {}", p.display()))?;
            check_owner(&lmeta, uid, require_root, &p)?;
            if lmeta.file_type().is_symlink() {
                let target = std::fs::canonicalize(&p)
                    .with_context(|| format!("broken or inaccessible symlink in .deps: {}", p.display()))?;
                if let Some(parent) = target.parent() {
                    if parent != Path::new("/") {
                        let _ = validate_dir_components(parent, uid, false, ".deps symlink target parent")?;
                    }
                }
                let tmeta =
                    target.symlink_metadata().with_context(|| format!("stat {}", target.display()))?;
                ensure!(
                    !tmeta.file_type().is_symlink() && (tmeta.is_file() || tmeta.is_dir()),
                    "unsafe symlink target in .deps: {}",
                    p.display()
                );
                check_owner(&tmeta, uid, require_root, &target)?;
                ensure!(
                    (tmeta.mode() & 0o022) == 0,
                    "writable symlink target refused in .deps: {}",
                    target.display()
                );
            } else if lmeta.is_dir() {
                ensure!((lmeta.mode() & 0o022) == 0, "writable directory refused in .deps: {}", p.display());
                stack.push(p);
            } else if lmeta.is_file() {
                ensure!((lmeta.mode() & 0o022) == 0, "writable file refused in .deps: {}", p.display());
            } else {
                bail!("unexpected special file in .deps: {}", p.display());
            }
        }
    }
    Ok(())
}

pub fn resolve_helper_dir_with(
    override_env: Option<&OsStr>,
    canonical_exe: &Path,
    uid: u32,
    tablet: bool,
) -> Result<ValidatedHelperDir> {
    if let Some(raw_ov) = override_env {
        let Some(ov_str) = raw_ov.to_str() else {
            bail!("KMSCUA_PRIVATE_LIBDIR is not valid UTF-8");
        };
        ensure!(!ov_str.is_empty(), "KMSCUA_PRIVATE_LIBDIR is set to an empty value");
        ensure!(!ov_str.chars().any(|c| c.is_control()), "KMSCUA_PRIVATE_LIBDIR contains control characters");
        let ov_path = Path::new(ov_str);
        ensure!(
            ov_path.is_absolute(),
            "KMSCUA_PRIVATE_LIBDIR must be an absolute path: {}",
            ov_path.display()
        );
        return validate_helper_dir(ov_path, uid, tablet).context("invalid KMSCUA_PRIVATE_LIBDIR override");
    }

    if let Some(prefix) = canonical_exe.parent().and_then(Path::parent) {
        let installed = prefix.join("lib/kmscua/private-desktop");
        match installed.symlink_metadata() {
            Ok(_) => {
                return validate_helper_dir(&installed, uid, tablet).with_context(|| {
                    format!("invalid installed private-desktop helpers at {}", installed.display())
                });
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("inspect {}", installed.display()));
            }
        }
    }

    if canonical_exe.file_name() == Some(OsStr::new("cua")) {
        if let Some(profile_dir) = canonical_exe.parent() {
            let profile_ok =
                matches!(profile_dir.file_name().and_then(OsStr::to_str), Some("debug" | "release"));
            if let Some(target_dir) = profile_dir.parent().filter(|_| profile_ok) {
                if target_dir.file_name() == Some(OsStr::new("target")) {
                    if let Some(repo_dir) = target_dir.parent() {
                        let repo_helper = repo_dir.join("private-desktop");
                        match repo_helper.symlink_metadata() {
                            Ok(_) => {
                                return validate_helper_dir(&repo_helper, uid, tablet).with_context(|| {
                                    format!(
                                        "invalid checkout private-desktop helpers at {}",
                                        repo_helper.display()
                                    )
                                });
                            }
                            Err(e) if e.kind() == ErrorKind::NotFound => {}
                            Err(e) => {
                                return Err(e).with_context(|| format!("inspect {}", repo_helper.display()));
                            }
                        }
                    }
                }
            }
        }
    }

    bail!(
        "private-desktop helpers not found relative to {} (install via packaging/install.sh or set KMSCUA_PRIVATE_LIBDIR=/abs/path/to/private-desktop)",
        canonical_exe.display()
    )
}

pub fn resolve_trusted_python(uid: u32) -> Result<PathBuf> {
    let env_path = std::env::var_os("PATH");
    resolve_trusted_python_with(uid, env_path.as_deref())
}

fn resolve_trusted_python_with(uid: u32, raw_path: Option<&OsStr>) -> Result<PathBuf> {
    let mut candidates = vec![PathBuf::from("/usr/bin/python3"), PathBuf::from("/usr/local/bin/python3")];
    if let Some(raw) = raw_path {
        for entry in std::env::split_paths(raw) {
            if entry.is_absolute() {
                let cand = entry.join("python3");
                if !candidates.contains(&cand) {
                    candidates.push(cand);
                }
            }
        }
    }

    let mut last_reason = None;
    for cand in candidates {
        let lmeta = match cand.symlink_metadata() {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                last_reason = Some(format!("{}: {e}", cand.display()));
                continue;
            }
        };
        if is_system_install_path(&cand) && lmeta.uid() != 0 {
            last_reason = Some(format!("{} is not owned by root", cand.display()));
            continue;
        }
        if lmeta.uid() != 0 && lmeta.uid() != uid {
            last_reason = Some(format!("{} has untrusted owner {}", cand.display(), lmeta.uid()));
            continue;
        }
        let real = match std::fs::canonicalize(&cand) {
            Ok(r) => r,
            Err(e) => {
                last_reason = Some(format!("canonicalize {}: {e}", cand.display()));
                continue;
            }
        };
        if let Err(e) = check_clean_utf8_path(&real, "python3") {
            last_reason = Some(format!("{}: {e}", real.display()));
            continue;
        }
        let Some(parent) = real.parent() else {
            continue;
        };
        if let Err(e) = validate_dir_components(parent, uid, true, "python3 parent") {
            last_reason = Some(format!("{e:#}"));
            continue;
        }
        let rmeta = match real.symlink_metadata() {
            Ok(m) => m,
            Err(e) => {
                last_reason = Some(format!("{}: {e}", real.display()));
                continue;
            }
        };
        let req_root = is_system_install_path(&real);
        if !rmeta.file_type().is_symlink()
            && rmeta.is_file()
            && (rmeta.mode() & 0o022) == 0
            && (rmeta.mode() & 0o111) != 0
            && ((req_root && rmeta.uid() == 0) || (!req_root && (rmeta.uid() == 0 || rmeta.uid() == uid)))
        {
            return Ok(real);
        }
        last_reason = Some(format!("{} failed ownership/mode checks", real.display()));
    }
    match last_reason {
        Some(detail) => bail!("no trusted python3 interpreter found ({detail})"),
        None => bail!("python3 not found in /usr/bin, /usr/local/bin or PATH"),
    }
}

fn validate_trusted_path_entry(p: &Path, uid: u32, require_root: bool) -> Option<String> {
    if !p.is_absolute() {
        return None;
    }
    let s = p.to_str()?;
    if s.is_empty() || s.chars().any(|c| c.is_control() || c == ':') {
        return None;
    }
    let lmeta = p.symlink_metadata().ok()?;
    let need_root = require_root || is_system_install_path(p);
    if (need_root && lmeta.uid() != 0) || (!need_root && lmeta.uid() != 0 && lmeta.uid() != uid) {
        return None;
    }
    let real = std::fs::canonicalize(p).ok()?;
    let real_str = real.to_str()?;
    if real_str.is_empty() || real_str.chars().any(|c| c.is_control() || c == ':') {
        return None;
    }
    let (_, rmeta) = validate_dir_components(&real, uid, true, "PATH").ok()?;
    let real_need_root = require_root || is_system_install_path(&real);
    if (real_need_root && rmeta.uid() != 0) || (!real_need_root && rmeta.uid() != 0 && rmeta.uid() != uid) {
        return None;
    }
    Some(real_str.to_owned())
}

fn build_controlled_path(uid: u32) -> String {
    let env_path = std::env::var_os("PATH");
    build_controlled_path_with(uid, env_path.as_deref())
}

fn build_controlled_path_with(uid: u32, raw_path: Option<&OsStr>) -> String {
    let mut dirs: Vec<String> = Vec::new();
    for def in ["/usr/local/bin", "/usr/bin", "/bin"] {
        if let Some(valid) = validate_trusted_path_entry(Path::new(def), uid, true) {
            if !dirs.iter().any(|d| d == &valid) {
                dirs.push(valid);
            }
        }
    }
    if dirs.is_empty() {
        dirs.push("/usr/bin".into());
        dirs.push("/bin".into());
    }
    if let Some(raw) = raw_path {
        for p in std::env::split_paths(raw) {
            if let Some(valid) = validate_trusted_path_entry(&p, uid, false) {
                if !dirs.iter().any(|d| d == &valid) {
                    dirs.push(valid);
                }
            }
        }
    }
    dirs.join(":")
}

fn validated_xdg_runtime_dir(uid: u32) -> Option<String> {
    let raw = std::env::var_os("XDG_RUNTIME_DIR")?;
    let text = raw.to_str()?;
    if text.is_empty() || text.chars().any(|c| c.is_control()) {
        return None;
    }
    let path = Path::new(text);
    let (_, meta) = validate_dir_components(path, uid, true, "XDG_RUNTIME_DIR").ok()?;
    (meta.uid() == uid && (meta.mode() & 0o077) == 0).then(|| text.to_owned())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadyRecord {
    v: u32,
    dir: String,
    dir_dev: u64,
    dir_ino: u64,
    control_dev: u64,
    control_ino: u64,
    width: u32,
    height: u32,
    tablet: bool,
    xwayland: bool,
}

#[derive(Clone)]
pub struct CommittedSession {
    pub dir: PathBuf,
    pub dir_str: String,
    pub control_str: String,
    pub desktop: Arc<PrivateDesktop>,
    pub alive_flag: Arc<AtomicBool>,
    pub exit_reason: Arc<Mutex<Option<String>>>,
}

#[derive(Debug, Clone)]
struct StartFailure {
    error: String,
}

enum WorkerCmd {
    CommitAck,
    Rollback,
    Fail,
    Shutdown,
}

#[derive(Clone)]
enum StopReason {
    RollbackToIdle,
    StickyFailure { dir: Option<PathBuf>, error: String },
    Closing,
}

enum State {
    Idle {
        next_gen: u64,
    },
    Starting {
        gen_id: u64,
        stop_flag: Arc<AtomicBool>,
        cmd_tx: Option<std::sync::mpsc::Sender<WorkerCmd>>,
        done_rx: tokio::sync::watch::Receiver<bool>,
        worker: Option<JoinHandle<()>>,
    },
    Running {
        gen_id: u64,
        session: CommittedSession,
        stop_flag: Arc<AtomicBool>,
        cmd_tx: Option<std::sync::mpsc::Sender<WorkerCmd>>,
        done_rx: tokio::sync::watch::Receiver<bool>,
        worker: Option<JoinHandle<()>>,
    },
    Stopping {
        gen_id: u64,
        reason: StopReason,
        done_rx: tokio::sync::watch::Receiver<bool>,
        worker: Option<JoinHandle<()>>,
    },
    Failed {
        dir: Option<PathBuf>,
        error: String,
        cleanup_error: Option<String>,
        done_rx: Option<tokio::sync::watch::Receiver<bool>>,
        worker: Option<JoinHandle<()>>,
    },
    Closed {
        cleanup_error: Option<String>,
        done_rx: Option<tokio::sync::watch::Receiver<bool>>,
        worker: Option<JoinHandle<()>>,
    },
}

struct LazyPrivateInner {
    cfg: LazyPrivateConfig,
    closing: AtomicBool,
    state: Mutex<State>,
}

impl Drop for LazyPrivateInner {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        let handle = {
            let mut st = self.state.lock().unwrap();
            match &mut *st {
                State::Starting { stop_flag, cmd_tx, worker, .. }
                | State::Running { stop_flag, cmd_tx, worker, .. } => {
                    stop_flag.store(true, Ordering::Release);
                    if let Some(tx) = cmd_tx.take() {
                        let _ = tx.send(WorkerCmd::Shutdown);
                    }
                    worker.take()
                }
                State::Stopping { worker, .. } => worker.take(),
                State::Failed { worker, .. } | State::Closed { worker, .. } => worker.take(),
                State::Idle { .. } => None,
            }
        };
        if let Some(h) = handle {
            if h.thread().id() != thread::current().id() {
                let _ = h.join();
            }
        }
    }
}

pub enum LazyAdmission {
    Ready,
    FailedDiagnostic,
}

pub struct LazyPrivateBackend {
    inner: Arc<LazyPrivateInner>,
}

struct PreCommitRollbackGuard {
    inner: Arc<LazyPrivateInner>,
    gen_id: u64,
    armed: bool,
}

impl PreCommitRollbackGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PreCommitRollbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let closing = self.inner.closing.load(Ordering::Acquire);
        let mut st = self.inner.state.lock().unwrap();
        let should_rollback = matches!(
            &*st,
            State::Starting { gen_id, .. } if *gen_id == self.gen_id
        );
        if !should_rollback {
            return;
        }
        let prev = std::mem::replace(&mut *st, State::Idle { next_gen: self.gen_id });
        if let State::Starting { gen_id, stop_flag, mut cmd_tx, done_rx, worker } = prev {
            stop_flag.store(true, Ordering::Release);
            if let Some(tx) = cmd_tx.take() {
                let cmd = if closing { WorkerCmd::Shutdown } else { WorkerCmd::Rollback };
                let _ = tx.send(cmd);
            }
            *st = State::Stopping {
                gen_id,
                reason: if closing { StopReason::Closing } else { StopReason::RollbackToIdle },
                done_rx,
                worker,
            };
        }
    }
}

fn spawn_stderr_collector<R: std::io::Read + Send + 'static>(
    reader: R,
) -> (Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let lines_bg = lines.clone();
    let handle = thread::spawn(move || {
        let mut buf_reader = BufReader::new(reader);
        let mut total_bytes = 0usize;
        loop {
            let mut line = String::new();
            match buf_reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let mut guard = lines_bg.lock().unwrap();
                    total_bytes += trimmed.len();
                    guard.push(trimmed);
                    while total_bytes > MAX_STDERR_TAIL_BYTES && guard.len() > 1 {
                        let removed = guard.remove(0);
                        total_bytes = total_bytes.saturating_sub(removed.len());
                    }
                }
            }
        }
    });
    (lines, handle)
}

fn format_stderr_tail(lines: &Arc<Mutex<Vec<String>>>) -> String {
    let guard = lines.lock().unwrap();
    if guard.is_empty() {
        String::new()
    } else {
        format!(" ({})", guard.join(" | "))
    }
}

fn shutdown_and_reap_child(
    child: &mut Child,
    mut stdin_writer: Option<ChildStdin>,
    budget: Duration,
    stderr_lines: &Arc<Mutex<Vec<String>>>,
    stderr_thread: Option<JoinHandle<()>>,
) -> std::result::Result<std::process::ExitStatus, String> {
    // Drop the sole lifetime pipe writer to trigger cooperative EOF teardown inside Python.
    drop(stdin_writer.take());
    let deadline = Instant::now() + budget;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some(h) = stderr_thread {
                    let _ = h.join();
                }
                return Ok(status);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    // Never kill the sole Python cleanup owner as a timeout shortcut: detach a
                    // background reaper so its child entry is reaped once it finishes.
                    let pid = child.id();
                    return Err(format!(
                        "private desktop supervisor (pid {pid}) exceeded {:.1}s cooperative shutdown budget{}",
                        budget.as_secs_f32(),
                        format_stderr_tail(stderr_lines)
                    ));
                }
                let left = deadline.saturating_duration_since(Instant::now());
                thread::sleep(left.min(WORKER_POLL_SLICE));
            }
            Err(e) => {
                return Err(format!(
                    "wait for private desktop supervisor failed: {e}{}",
                    format_stderr_tail(stderr_lines)
                ));
            }
        }
    }
}

fn detach_background_reaper(mut child: Child, stderr_thread: Option<JoinHandle<()>>) {
    let _ = thread::Builder::new().name("kmscua-lazy-reaper".into()).spawn(move || {
        let _ = child.wait();
        if let Some(h) = stderr_thread {
            let _ = h.join();
        }
    });
}

impl LazyPrivateBackend {
    pub fn new(cfg: LazyPrivateConfig) -> Self {
        Self {
            inner: Arc::new(LazyPrivateInner {
                cfg,
                closing: AtomicBool::new(false),
                state: Mutex::new(State::Idle { next_gen: 0 }),
            }),
        }
    }

    pub fn begin_shutdown(&self) {
        self.inner.closing.store(true, Ordering::Release);
        let mut st = self.inner.state.lock().unwrap();
        match &mut *st {
            State::Idle { .. } => {
                *st = State::Closed { cleanup_error: None, done_rx: None, worker: None };
            }
            State::Starting { gen_id, stop_flag, cmd_tx, done_rx, worker }
            | State::Running { gen_id, stop_flag, cmd_tx, done_rx, worker, .. } => {
                let g = *gen_id;
                stop_flag.store(true, Ordering::Release);
                if let Some(tx) = cmd_tx.take() {
                    let _ = tx.send(WorkerCmd::Shutdown);
                }
                let rx = done_rx.clone();
                let w = worker.take();
                *st = State::Stopping { gen_id: g, reason: StopReason::Closing, done_rx: rx, worker: w };
            }
            State::Stopping { reason, .. } => {
                *reason = StopReason::Closing;
            }
            State::Failed { .. } | State::Closed { .. } => {}
        }
    }

    pub async fn finish_shutdown(&self) -> Result<()> {
        self.begin_shutdown();
        let wait_rx = {
            let st = self.inner.state.lock().unwrap();
            match &*st {
                State::Stopping { done_rx, .. } => Some(done_rx.clone()),
                State::Failed { done_rx, .. } | State::Closed { done_rx, .. } => done_rx.clone(),
                State::Idle { .. } | State::Starting { .. } | State::Running { .. } => None,
            }
        };
        if let Some(mut rx) = wait_rx {
            wait_worker_done(&mut rx).await;
        }
        let (worker, err_msg) = {
            let mut st = self.inner.state.lock().unwrap();
            match &mut *st {
                State::Closed { cleanup_error, worker, .. } | State::Failed { cleanup_error, worker, .. } => {
                    (worker.take(), cleanup_error.clone())
                }
                State::Stopping { worker, .. } => (worker.take(), None),
                _ => (None, None),
            }
        };
        if let Some(handle) = worker {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
        let post_err = {
            let st = self.inner.state.lock().unwrap();
            match &*st {
                State::Closed { cleanup_error, .. } | State::Failed { cleanup_error, .. } => {
                    cleanup_error.clone().or(err_msg)
                }
                _ => err_msg,
            }
        };
        if let Some(e) = post_err {
            bail!("{e}");
        }
        Ok(())
    }

    pub fn retire_failed(&self, cause: impl Into<String>) {
        let cause = cause.into();
        let mut st = self.inner.state.lock().unwrap();
        match &mut *st {
            State::Running { gen_id, session, stop_flag, cmd_tx, done_rx, worker } => {
                let g = *gen_id;
                let dir = Some(session.dir.clone());
                session.alive_flag.store(false, Ordering::Release);
                stop_flag.store(true, Ordering::Release);
                if let Some(tx) = cmd_tx.take() {
                    let _ = tx.send(WorkerCmd::Fail);
                }
                let rx = done_rx.clone();
                let w = worker.take();
                *st = State::Stopping {
                    gen_id: g,
                    reason: StopReason::StickyFailure { dir, error: cause },
                    done_rx: rx,
                    worker: w,
                };
            }
            _ => {}
        }
    }

    pub fn empty_screen_hint_for_pin(&self, expected_pin: Option<(u64, u64)>) -> Option<String> {
        let session = {
            let st = self.inner.state.lock().unwrap();
            match &*st {
                State::Running { session, .. } if session.alive_flag.load(Ordering::Acquire) => {
                    session.clone()
                }
                _ => return None,
            }
        };
        if session.desktop.verify_live_pin().is_err() {
            return None;
        }
        if let Some(want) = expected_pin {
            if let Endpoint::Private { original_pin, .. } = session.desktop.endpoint() {
                let Ok(meta) = original_pin.metadata() else {
                    return None;
                };
                if (meta.dev(), meta.ino()) != want {
                    return None;
                }
            }
        }
        Some(format!(
            "No app windows yet. Run {} {} run -- PROGRAM in a shell on this host, then take another screenshot.",
            posix_shell_quote(&session.control_str),
            posix_shell_quote(&session.dir_str),
        ))
    }

    fn active_session(&self) -> Result<CommittedSession> {
        let session = {
            let st = self.inner.state.lock().unwrap();
            match &*st {
                State::Running { session, .. } => session.clone(),
                State::Failed { error, .. }
                | State::Stopping { reason: StopReason::StickyFailure { error, .. }, .. } => {
                    bail!("{error}");
                }
                State::Closed { .. } | State::Stopping { reason: StopReason::Closing, .. } => {
                    bail!("private desktop session is closed");
                }
                State::Idle { .. }
                | State::Starting { .. }
                | State::Stopping { reason: StopReason::RollbackToIdle, .. } => {
                    bail!("lazy private desktop has not been initialized")
                }
            }
        };
        if !session.alive_flag.load(Ordering::Acquire) {
            let reason = session
                .exit_reason
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "private desktop exited unexpectedly".into());
            self.retire_failed(reason.clone());
            bail!("{reason}");
        }
        if let Err(pin_err) = session.desktop.verify_live_pin() {
            let msg = format!("{pin_err:#}");
            self.retire_failed(msg.clone());
            bail!("{msg}");
        }
        Ok(session)
    }

    fn format_failed_doctor(&self, dir: Option<&Path>, detail: &str, buttons: Option<Handedness>) -> String {
        let note = match dir {
            Some(d) => format!("lazy private desktop unavailable at {}: {detail}", d.display()),
            None => format!("lazy private desktop failed to start: {detail}"),
        };
        let report = json!({
            "client_build": env!("KMSCUA_BUILD"),
            "private_dir": dir.and_then(|d| d.to_str()).map(Value::from).unwrap_or(Value::Null),
            "private_lazy": true,
            "daemon": null,
            "daemon_error": detail,
            "focus": null,
            "can_screenshot": false,
            "can_input": false,
            "can_pen": false,
            "can_paste_unicode": false,
            "buttons": buttons,
            "notes": [note],
        });
        serde_json::to_string_pretty(&report).unwrap_or_default()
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
        tokio::pin!(ct_fut);
        let mut commit_fn = Some(commit_endpoint);
        loop {
            if ct_cancelled() {
                return Err(rmcp::ErrorData::internal_error("request cancelled", None));
            }
            if self.inner.closing.load(Ordering::Acquire) || *shutdown_rx.borrow() {
                return Err(rmcp::ErrorData::internal_error("server shutting down", None));
            }

            enum Step {
                AlreadyRunning(CommittedSession),
                AlreadyFailed(String),
                WaitRollback(tokio::sync::watch::Receiver<bool>),
                Reserved {
                    gen_id: u64,
                    stop_flag: Arc<AtomicBool>,
                    cmd_rx: std::sync::mpsc::Receiver<WorkerCmd>,
                    done_tx: tokio::sync::watch::Sender<bool>,
                },
            }

            let step = {
                let mut st = self.inner.state.lock().unwrap();
                if self.inner.closing.load(Ordering::Acquire) {
                    return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                }
                match &mut *st {
                    State::Running { session, .. } => Step::AlreadyRunning(session.clone()),
                    State::Failed { error, .. }
                    | State::Stopping { reason: StopReason::StickyFailure { error, .. }, .. } => {
                        Step::AlreadyFailed(error.clone())
                    }
                    State::Closed { .. } | State::Stopping { reason: StopReason::Closing, .. } => {
                        return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                    }
                    State::Stopping { reason: StopReason::RollbackToIdle, done_rx, .. }
                    | State::Starting { done_rx, .. } => Step::WaitRollback(done_rx.clone()),
                    State::Idle { next_gen } => {
                        let gen_id = *next_gen + 1;
                        let stop_flag = Arc::new(AtomicBool::new(false));
                        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
                        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
                        *st = State::Starting {
                            gen_id,
                            stop_flag: stop_flag.clone(),
                            cmd_tx: Some(cmd_tx),
                            done_rx,
                            worker: None,
                        };
                        Step::Reserved { gen_id, stop_flag, cmd_rx, done_tx }
                    }
                }
            };

            match step {
                Step::AlreadyRunning(session) => {
                    if !session.alive_flag.load(Ordering::Acquire) {
                        let reason = session
                            .exit_reason
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| "private desktop exited unexpectedly".into());
                        self.retire_failed(reason.clone());
                        if tool_name == "doctor" {
                            return Ok(LazyAdmission::FailedDiagnostic);
                        }
                        return Err(rmcp::ErrorData::internal_error(reason, None));
                    }
                    return Ok(LazyAdmission::Ready);
                }
                Step::AlreadyFailed(error) => {
                    if tool_name == "doctor" {
                        return Ok(LazyAdmission::FailedDiagnostic);
                    }
                    return Err(rmcp::ErrorData::internal_error(error, None));
                }
                Step::WaitRollback(mut wait_rx) => {
                    let mut shut = shutdown_rx.clone();
                    tokio::select! {
                        biased;
                        _ = &mut ct_fut => {
                            return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                        }
                        _ = wait_for_true(&mut shut) => {
                            return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                        }
                        _ = wait_worker_done(&mut wait_rx) => {
                            continue;
                        }
                    }
                }
                Step::Reserved { gen_id, stop_flag, cmd_rx, done_tx } => {
                    let mut rollback_guard =
                        PreCommitRollbackGuard { inner: self.inner.clone(), gen_id, armed: true };
                    let (cand_tx, cand_rx) = tokio::sync::oneshot::channel::<
                        std::result::Result<CommittedSession, StartFailure>,
                    >();
                    let weak_inner = Arc::downgrade(&self.inner);
                    let cfg = self.inner.cfg.clone();
                    let spawn_res =
                        thread::Builder::new().name("kmscua-lazy-private".into()).spawn(move || {
                            run_worker(weak_inner, gen_id, cfg, stop_flag, cmd_rx, cand_tx, done_tx);
                        });
                    let handle = match spawn_res {
                        Ok(h) => h,
                        Err(e) => {
                            let msg = format!("failed to spawn lazy private supervisor thread: {e}");
                            rollback_guard.disarm();
                            let mut st = self.inner.state.lock().unwrap();
                            *st = State::Failed {
                                dir: None,
                                error: msg.clone(),
                                cleanup_error: None,
                                done_rx: None,
                                worker: None,
                            };
                            if tool_name == "doctor" {
                                return Ok(LazyAdmission::FailedDiagnostic);
                            }
                            return Err(rmcp::ErrorData::internal_error(msg, None));
                        }
                    };
                    let orphan_handle = {
                        let mut st = self.inner.state.lock().unwrap();
                        match &mut *st {
                            State::Starting { gen_id: g, worker, .. }
                            | State::Running { gen_id: g, worker, .. }
                            | State::Stopping { gen_id: g, worker, .. }
                                if *g == gen_id =>
                            {
                                *worker = Some(handle);
                                None
                            }
                            State::Failed { worker, .. } | State::Closed { worker, .. }
                                if worker.is_none() =>
                            {
                                *worker = Some(handle);
                                None
                            }
                            _ => Some(handle),
                        }
                    };
                    if let Some(h) = orphan_handle {
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = h.join();
                        })
                        .await;
                    }

                    let mut shut = shutdown_rx.clone();
                    let cand_outcome = tokio::select! {
                        biased;
                        _ = &mut ct_fut => {
                            return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                        }
                        _ = wait_for_true(&mut shut) => {
                            return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                        }
                        res = cand_rx => res,
                    };

                    if ct_cancelled() {
                        return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                    }
                    if self.inner.closing.load(Ordering::Acquire) || *shutdown_rx.borrow() {
                        return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                    }

                    match cand_outcome {
                        Err(_) => {
                            if ct_cancelled() {
                                return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                            }
                            if self.inner.closing.load(Ordering::Acquire) || *shutdown_rx.borrow() {
                                return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                            }
                            let msg = "lazy private desktop startup aborted unexpectedly".to_owned();
                            {
                                let mut st = self.inner.state.lock().unwrap();
                                let prev = std::mem::replace(&mut *st, State::Idle { next_gen: gen_id });
                                *st = match prev {
                                    State::Starting { gen_id: g, stop_flag, mut cmd_tx, done_rx, worker }
                                        if g == gen_id =>
                                    {
                                        stop_flag.store(true, Ordering::Release);
                                        if let Some(tx) = cmd_tx.take() {
                                            let _ = tx.send(WorkerCmd::Fail);
                                        }
                                        if *done_rx.borrow() || done_rx.has_changed().is_err() {
                                            State::Failed {
                                                dir: None,
                                                error: msg.clone(),
                                                cleanup_error: None,
                                                done_rx: Some(done_rx),
                                                worker,
                                            }
                                        } else {
                                            State::Stopping {
                                                gen_id: g,
                                                reason: StopReason::StickyFailure {
                                                    dir: None,
                                                    error: msg.clone(),
                                                },
                                                done_rx,
                                                worker,
                                            }
                                        }
                                    }
                                    other => other,
                                };
                            }
                            rollback_guard.disarm();
                            if tool_name == "doctor" {
                                return Ok(LazyAdmission::FailedDiagnostic);
                            }
                            return Err(rmcp::ErrorData::internal_error(msg, None));
                        }
                        Ok(Err(fail)) => {
                            // Worker already reaped and recorded sticky State::Failed.
                            rollback_guard.disarm();
                            if ct_cancelled() {
                                return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                            }
                            if tool_name == "doctor" {
                                return Ok(LazyAdmission::FailedDiagnostic);
                            }
                            return Err(rmcp::ErrorData::internal_error(fail.error, None));
                        }
                        Ok(Ok(candidate)) => {
                            // Commit synchronously under state lock with ZERO awaits!
                            let mut st = self.inner.state.lock().unwrap();
                            if ct_cancelled() {
                                return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                            }
                            if self.inner.closing.load(Ordering::Acquire) || *shutdown_rx.borrow() {
                                return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                            }
                            if !candidate.alive_flag.load(Ordering::Acquire) {
                                let msg = candidate
                                    .exit_reason
                                    .lock()
                                    .unwrap()
                                    .clone()
                                    .unwrap_or_else(|| "private desktop exited before commit".into());
                                fail_starting_locked(
                                    &mut st,
                                    gen_id,
                                    Some(candidate.dir.clone()),
                                    msg.clone(),
                                );
                                rollback_guard.disarm();
                                if tool_name == "doctor" {
                                    return Ok(LazyAdmission::FailedDiagnostic);
                                }
                                return Err(rmcp::ErrorData::internal_error(msg, None));
                            }
                            if let Err(pin_err) = candidate.desktop.verify_live_pin() {
                                let msg = format!("private desktop pin invalid before commit: {pin_err:#}");
                                fail_starting_locked(
                                    &mut st,
                                    gen_id,
                                    Some(candidate.dir.clone()),
                                    msg.clone(),
                                );
                                rollback_guard.disarm();
                                if tool_name == "doctor" {
                                    return Ok(LazyAdmission::FailedDiagnostic);
                                }
                                return Err(rmcp::ErrorData::internal_error(msg, None));
                            }
                            let do_commit = commit_fn.take().expect("commit closure consumed once");
                            if let Err(ep_err) = do_commit(&candidate.desktop) {
                                let msg = format!("private desktop endpoint commit failed: {ep_err:#}");
                                fail_starting_locked(
                                    &mut st,
                                    gen_id,
                                    Some(candidate.dir.clone()),
                                    msg.clone(),
                                );
                                rollback_guard.disarm();
                                if tool_name == "doctor" {
                                    return Ok(LazyAdmission::FailedDiagnostic);
                                }
                                return Err(rmcp::ErrorData::internal_error(msg, None));
                            }

                            let prev = std::mem::replace(&mut *st, State::Idle { next_gen: gen_id });
                            match prev {
                                State::Starting { gen_id: g, stop_flag, cmd_tx, done_rx, worker }
                                    if g == gen_id =>
                                {
                                    let Some(tx) = cmd_tx else {
                                        let msg = "lazy worker channel missing at commit".to_owned();
                                        *st = State::Failed {
                                            dir: Some(candidate.dir),
                                            error: msg.clone(),
                                            cleanup_error: None,
                                            done_rx: Some(done_rx),
                                            worker,
                                        };
                                        rollback_guard.disarm();
                                        return Err(rmcp::ErrorData::internal_error(msg, None));
                                    };
                                    if tx.send(WorkerCmd::CommitAck).is_err() {
                                        let msg =
                                            "lazy worker exited before commit acknowledgement".to_owned();
                                        *st = State::Failed {
                                            dir: Some(candidate.dir),
                                            error: msg.clone(),
                                            cleanup_error: None,
                                            done_rx: Some(done_rx),
                                            worker,
                                        };
                                        rollback_guard.disarm();
                                        if tool_name == "doctor" {
                                            return Ok(LazyAdmission::FailedDiagnostic);
                                        }
                                        return Err(rmcp::ErrorData::internal_error(msg, None));
                                    }
                                    *st = State::Running {
                                        gen_id,
                                        session: candidate,
                                        stop_flag,
                                        cmd_tx: Some(tx),
                                        done_rx,
                                        worker,
                                    };
                                    rollback_guard.disarm();
                                    return Ok(LazyAdmission::Ready);
                                }
                                other => {
                                    *st = other;
                                    return Err(rmcp::ErrorData::internal_error(
                                        "lazy session state changed before commit",
                                        None,
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn wait_for_true(rx: &mut tokio::sync::watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn wait_worker_done(rx: &mut tokio::sync::watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

fn fail_starting_locked(st: &mut State, gen_id: u64, dir: Option<PathBuf>, error: String) {
    if matches!(&*st, State::Starting { gen_id: g, .. } if *g == gen_id) {
        let prev = std::mem::replace(st, State::Idle { next_gen: gen_id });
        if let State::Starting { stop_flag, mut cmd_tx, done_rx, worker, .. } = prev {
            stop_flag.store(true, Ordering::Release);
            if let Some(tx) = cmd_tx.take() {
                let _ = tx.send(WorkerCmd::Fail);
            }
            *st =
                State::Stopping { gen_id, reason: StopReason::StickyFailure { dir, error }, done_rx, worker };
        }
    }
}

fn finish_worker_state(
    weak_inner: &Weak<LazyPrivateInner>,
    gen_id: u64,
    default_fail: Option<(Option<PathBuf>, String)>,
    reap_err: Option<String>,
    done_tx: &tokio::sync::watch::Sender<bool>,
) {
    if let Some(inner) = weak_inner.upgrade() {
        let closing = inner.closing.load(Ordering::Acquire);
        let mut st = inner.state.lock().unwrap();
        let prev = std::mem::replace(&mut *st, State::Idle { next_gen: gen_id });
        *st = match prev {
            State::Stopping { gen_id: g, reason, done_rx, worker } if g == gen_id => match reason {
                StopReason::Closing => {
                    State::Closed { cleanup_error: reap_err, done_rx: Some(done_rx), worker }
                }
                StopReason::RollbackToIdle => {
                    if closing {
                        State::Closed { cleanup_error: reap_err, done_rx: Some(done_rx), worker }
                    } else if let Some(err) = reap_err {
                        State::Failed {
                            dir: None,
                            error: err.clone(),
                            cleanup_error: Some(err),
                            done_rx: Some(done_rx),
                            worker,
                        }
                    } else {
                        if let Some(h) = worker {
                            drop(h);
                        }
                        State::Idle { next_gen: gen_id }
                    }
                }
                StopReason::StickyFailure { dir, error } => {
                    let full_err = match &reap_err {
                        Some(re) => format!("{error}; cleanup failed: {re}"),
                        None => error,
                    };
                    if closing {
                        State::Closed { cleanup_error: reap_err, done_rx: Some(done_rx), worker }
                    } else {
                        State::Failed {
                            dir,
                            error: full_err,
                            cleanup_error: reap_err,
                            done_rx: Some(done_rx),
                            worker,
                        }
                    }
                }
            },
            State::Starting { gen_id: g, done_rx, worker, .. }
            | State::Running { gen_id: g, done_rx, worker, .. }
                if g == gen_id =>
            {
                if closing {
                    State::Closed { cleanup_error: reap_err, done_rx: Some(done_rx), worker }
                } else {
                    let (dir, err) = default_fail.unwrap_or_else(|| {
                        (
                            None,
                            reap_err.clone().unwrap_or_else(|| "private desktop exited unexpectedly".into()),
                        )
                    });
                    State::Failed { dir, error: err, cleanup_error: reap_err, done_rx: Some(done_rx), worker }
                }
            }
            other => other,
        };
    }
    let _ = done_tx.send(true);
}

fn run_worker(
    weak_inner: Weak<LazyPrivateInner>,
    gen_id: u64,
    cfg: LazyPrivateConfig,
    stop_flag: Arc<AtomicBool>,
    cmd_rx: std::sync::mpsc::Receiver<WorkerCmd>,
    cand_tx: tokio::sync::oneshot::Sender<std::result::Result<CommittedSession, StartFailure>>,
    done_tx: tokio::sync::watch::Sender<bool>,
) {
    let deadline = Instant::now() + cfg.launch_timeout;
    let should_stop = || stop_flag.load(Ordering::Acquire);

    if should_stop() {
        finish_worker_state(&weak_inner, gen_id, None, None, &done_tx);
        return;
    }

    let preflight = (|| -> Result<(ValidatedHelperDir, PathBuf, u32)> {
        let uid = std::fs::metadata("/proc/self").context("inspect /proc/self")?.uid();
        let raw_exe = std::env::current_exe().context("locate cua executable")?;
        let canonical_exe =
            std::fs::canonicalize(&raw_exe).with_context(|| format!("canonicalize {}", raw_exe.display()))?;
        let ov_env = match &cfg.libdir_override {
            Some(ov) => Some(ov.clone()),
            None => std::env::var_os("KMSCUA_PRIVATE_LIBDIR"),
        };
        let helper = resolve_helper_dir_with(ov_env.as_deref(), &canonical_exe, uid, cfg.tablet)?;
        let python = resolve_trusted_python(uid)?;
        Ok((helper, python, uid))
    })();

    let (helper, python, uid) = match preflight {
        Ok(v) => v,
        Err(e) => {
            if should_stop() {
                finish_worker_state(&weak_inner, gen_id, None, None, &done_tx);
                return;
            }
            let msg = format!("{e:#}");
            finish_worker_state(&weak_inner, gen_id, Some((None, msg.clone())), None, &done_tx);
            let _ = cand_tx.send(Err(StartFailure { error: msg }));
            return;
        }
    };

    if should_stop() {
        finish_worker_state(&weak_inner, gen_id, None, None, &done_tx);
        return;
    }

    let pair_res = UnixStream::pair().context("create private readiness socketpair");
    let (mut ready_parent, ready_child) = match pair_res {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("{e:#}");
            finish_worker_state(&weak_inner, gen_id, Some((None, msg.clone())), None, &done_tx);
            let _ = cand_tx.send(Err(StartFailure { error: msg }));
            return;
        }
    };

    let mut cmd = Command::new(&python);
    cmd.args(["-E", "-s", "-B"]).arg(&helper.start_path).args([
        "--lazy-session",
        "--exit-on-stdin-eof",
        "--size",
        &cfg.size,
    ]);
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

    cmd.env_clear();
    cmd.env("PATH", build_controlled_path(uid));
    for key in ["USER", "LOGNAME", "LANG", "LC_ALL", "TZ"] {
        if let Some(val) = std::env::var_os(key).and_then(|v| v.into_string().ok()) {
            if !val.is_empty() && !val.chars().any(|c| c.is_control()) {
                cmd.env(key, val);
            }
        }
    }
    if let Some(xdg) = validated_xdg_runtime_dir(uid) {
        cmd.env("XDG_RUNTIME_DIR", xdg);
    }
    if cfg.memory_max.is_some() {
        if let Some(bus) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").and_then(|v| v.into_string().ok()) {
            if !bus.is_empty() && !bus.chars().any(|c| c.is_control()) {
                cmd.env("DBUS_SESSION_BUS_ADDRESS", bus);
            }
        }
    }

    cmd.current_dir("/")
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(OwnedFd::from(ready_child)))
        .stderr(Stdio::piped());

    if should_stop() {
        finish_worker_state(&weak_inner, gen_id, None, None, &done_tx);
        return;
    }

    let spawn_result = cmd.spawn().with_context(|| format!("spawn {}", helper.start_path.display()));
    // Drop `cmd` immediately so its `Stdio::from(ready_child)` FD closes in the parent process!
    drop(cmd);
    let mut child = match spawn_result {
        Ok(c) => c,
        Err(e) => {
            if should_stop() {
                finish_worker_state(&weak_inner, gen_id, None, None, &done_tx);
                return;
            }
            let msg = format!("{e:#}");
            finish_worker_state(&weak_inner, gen_id, Some((None, msg.clone())), None, &done_tx);
            let _ = cand_tx.send(Err(StartFailure { error: msg }));
            return;
        }
    };

    let stdin_writer = child.stdin.take();
    let (stderr_lines, mut stderr_thread) = match child.stderr.take() {
        Some(err_pipe) => {
            let (lines, th) = spawn_stderr_collector(err_pipe);
            (lines, Some(th))
        }
        None => (Arc::new(Mutex::new(Vec::new())), None),
    };

    if should_stop() {
        let reap_res = shutdown_and_reap_child(
            &mut child,
            stdin_writer,
            cfg.shutdown_budget,
            &stderr_lines,
            stderr_thread.take(),
        );
        let reap_err = match reap_res {
            Ok(st) if st.success() => None,
            Ok(st) => Some(format!(
                "cancelled lazy desktop cleanup exited with {st}{}",
                format_stderr_tail(&stderr_lines)
            )),
            Err(err) => {
                detach_background_reaper(child, stderr_thread.take());
                Some(err)
            }
        };
        finish_worker_state(&weak_inner, gen_id, None, reap_err, &done_tx);
        return;
    }

    // Read READY JSON line while monitoring child liveness and stop_flag.
    let child_cell = Mutex::new(&mut child);
    let raw_ready_res = read_bounded_ready_line(&mut ready_parent, MAX_READY_BYTES, deadline, &|| {
        if should_stop() {
            bail!("request cancelled");
        }
        let mut c = child_cell.lock().unwrap();
        if let Some(status) = c.try_wait().context("poll private desktop launcher")? {
            bail!("private desktop launcher exited ({status}) before readiness");
        }
        Ok(())
    });
    drop(ready_parent);
    drop(child_cell);

    let mut announced_dir: Option<PathBuf> = None;
    let attach_res: Result<CommittedSession> = (|| {
        let raw_line = raw_ready_res?;
        let rec: ReadyRecord =
            serde_json::from_slice(&raw_line).context("decode private desktop readiness JSON")?;
        ensure!(rec.v == 1, "unsupported private desktop readiness version {}", rec.v);
        ensure!(
            !rec.dir.is_empty() && !rec.dir.chars().any(|c| c.is_control()),
            "invalid session directory in readiness record"
        );
        let dir_path = PathBuf::from(&rec.dir);
        ensure!(dir_path.is_absolute(), "readiness session directory must be absolute");
        announced_dir = Some(dir_path.clone());
        ensure!(
            rec.width == cfg.width
                && rec.height == cfg.height
                && rec.tablet == cfg.tablet
                && rec.xwayland == cfg.xwayland,
            "private desktop readiness record did not match requested options"
        );
        if should_stop() {
            bail!("request cancelled");
        }
        if let Some(status) = child.try_wait().context("poll private desktop launcher")? {
            bail!("private desktop launcher exited ({status}) during attach");
        }
        let expected = ExpectedPrivateSession {
            dir_id: (rec.dir_dev, rec.dir_ino),
            control_id: (rec.control_dev, rec.control_ino),
            width: cfg.width,
            height: cfg.height,
            tablet: cfg.tablet,
        };
        let desktop = PrivateDesktop::open_expected_until(&dir_path, Some(expected), deadline, &should_stop)?;
        if should_stop() {
            bail!("request cancelled");
        }
        if let Some(status) = child.try_wait().context("poll private desktop launcher")? {
            bail!("private desktop launcher exited ({status}) before commit");
        }
        Ok(CommittedSession {
            dir: dir_path,
            dir_str: rec.dir,
            control_str: helper.control_str.clone(),
            desktop: Arc::new(desktop),
            alive_flag: Arc::new(AtomicBool::new(true)),
            exit_reason: Arc::new(Mutex::new(None)),
        })
    })();

    let session = match attach_res {
        Ok(s) => s,
        Err(err) => {
            let was_stopped = should_stop();
            let reap_res = shutdown_and_reap_child(
                &mut child,
                stdin_writer,
                cfg.shutdown_budget,
                &stderr_lines,
                stderr_thread.take(),
            );
            let tail = format_stderr_tail(&stderr_lines);
            let reap_err = match reap_res {
                Ok(st) if st.success() => None,
                Ok(st) if was_stopped => {
                    Some(format!("cancelled lazy desktop cleanup exited with {st}{tail}"))
                }
                Ok(_) => None,
                Err(re) => {
                    detach_background_reaper(child, stderr_thread.take());
                    Some(re)
                }
            };
            if was_stopped {
                finish_worker_state(&weak_inner, gen_id, None, reap_err, &done_tx);
                return;
            }
            let mut full_msg = format!("{err:#}{tail}");
            if let Some(ref re) = reap_err {
                full_msg = format!("{full_msg}; {re}");
            }
            finish_worker_state(
                &weak_inner,
                gen_id,
                Some((announced_dir.clone(), full_msg.clone())),
                reap_err,
                &done_tx,
            );
            let _ = cand_tx.send(Err(StartFailure { error: full_msg }));
            return;
        }
    };

    let alive_flag = session.alive_flag.clone();
    let exit_reason = session.exit_reason.clone();
    let committed_dir = session.dir.clone();

    if cand_tx.send(Ok(session)).is_err() {
        // Turn dropped before receiving candidate -> roll back cleanly!
        let reap_res = shutdown_and_reap_child(
            &mut child,
            stdin_writer,
            cfg.shutdown_budget,
            &stderr_lines,
            stderr_thread.take(),
        );
        let reap_err = match reap_res {
            Ok(st) if st.success() => None,
            Ok(st) => Some(format!(
                "cancelled lazy desktop cleanup exited with {st}{}",
                format_stderr_tail(&stderr_lines)
            )),
            Err(re) => {
                detach_background_reaper(child, stderr_thread.take());
                Some(re)
            }
        };
        finish_worker_state(&weak_inner, gen_id, None, reap_err, &done_tx);
        return;
    }

    // Wait for CommitAck vs Rollback/Fail/Shutdown before entering Running loop.
    loop {
        if should_stop() {
            let reap_res = shutdown_and_reap_child(
                &mut child,
                stdin_writer,
                cfg.shutdown_budget,
                &stderr_lines,
                stderr_thread.take(),
            );
            let reap_err = match reap_res {
                Ok(st) if st.success() => None,
                Ok(st) => Some(format!(
                    "lazy desktop cleanup exited with {st}{}",
                    format_stderr_tail(&stderr_lines)
                )),
                Err(re) => {
                    detach_background_reaper(child, stderr_thread.take());
                    Some(re)
                }
            };
            finish_worker_state(&weak_inner, gen_id, None, reap_err, &done_tx);
            return;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some(h) = stderr_thread.take() {
                    let _ = h.join();
                }
                let msg = format!(
                    "private desktop exited unexpectedly ({status}) before commit{}",
                    format_stderr_tail(&stderr_lines)
                );
                *exit_reason.lock().unwrap() = Some(msg.clone());
                alive_flag.store(false, Ordering::Release);
                finish_worker_state(&weak_inner, gen_id, Some((Some(committed_dir), msg)), None, &done_tx);
                return;
            }
            Ok(None) => {}
            Err(e) => {
                let msg = format!("poll private desktop failed: {e}");
                *exit_reason.lock().unwrap() = Some(msg.clone());
                alive_flag.store(false, Ordering::Release);
                let reap_res = shutdown_and_reap_child(
                    &mut child,
                    stdin_writer,
                    cfg.shutdown_budget,
                    &stderr_lines,
                    stderr_thread.take(),
                );
                let reap_err = match reap_res {
                    Ok(st) if st.success() => None,
                    Ok(st) => Some(format!("shutdown exited with {st}")),
                    Err(re) => {
                        detach_background_reaper(child, stderr_thread.take());
                        Some(re)
                    }
                };
                finish_worker_state(
                    &weak_inner,
                    gen_id,
                    Some((Some(committed_dir), msg)),
                    reap_err,
                    &done_tx,
                );
                return;
            }
        }
        match cmd_rx.recv_timeout(WORKER_POLL_SLICE) {
            Ok(WorkerCmd::CommitAck) => break,
            Ok(WorkerCmd::Rollback | WorkerCmd::Shutdown | WorkerCmd::Fail)
            | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                stop_flag.store(true, Ordering::Release);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }

    // Running monitor loop: watch child liveness and stop commands until shutdown or crash.
    loop {
        if should_stop() {
            alive_flag.store(false, Ordering::Release);
            let reap_res = shutdown_and_reap_child(
                &mut child,
                stdin_writer,
                cfg.shutdown_budget,
                &stderr_lines,
                stderr_thread.take(),
            );
            let reap_err = match reap_res {
                Ok(st) if st.success() => None,
                Ok(st) => Some(format!(
                    "private desktop shutdown exited with {st}{}",
                    format_stderr_tail(&stderr_lines)
                )),
                Err(re) => {
                    detach_background_reaper(child, stderr_thread.take());
                    Some(re)
                }
            };
            finish_worker_state(
                &weak_inner,
                gen_id,
                Some((Some(committed_dir), "private desktop stopped".into())),
                reap_err,
                &done_tx,
            );
            return;
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some(h) = stderr_thread.take() {
                    let _ = h.join();
                }
                let msg = format!(
                    "private desktop exited unexpectedly ({status}){}; reconnect MCP to start a new session",
                    format_stderr_tail(&stderr_lines)
                );
                *exit_reason.lock().unwrap() = Some(msg.clone());
                alive_flag.store(false, Ordering::Release);
                finish_worker_state(&weak_inner, gen_id, Some((Some(committed_dir), msg)), None, &done_tx);
                return;
            }
            Ok(None) => {}
            Err(e) => {
                let msg = format!("poll running private desktop failed: {e}");
                *exit_reason.lock().unwrap() = Some(msg.clone());
                alive_flag.store(false, Ordering::Release);
                let reap_res = shutdown_and_reap_child(
                    &mut child,
                    stdin_writer,
                    cfg.shutdown_budget,
                    &stderr_lines,
                    stderr_thread.take(),
                );
                let reap_err = match reap_res {
                    Ok(st) if st.success() => None,
                    Ok(st) => Some(format!("shutdown exited with {st}")),
                    Err(re) => {
                        detach_background_reaper(child, stderr_thread.take());
                        Some(re)
                    }
                };
                finish_worker_state(
                    &weak_inner,
                    gen_id,
                    Some((Some(committed_dir), msg)),
                    reap_err,
                    &done_tx,
                );
                return;
            }
        }

        match cmd_rx.recv_timeout(Duration::from_millis(45)) {
            Ok(WorkerCmd::Shutdown | WorkerCmd::Fail | WorkerCmd::Rollback)
            | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                stop_flag.store(true, Ordering::Release);
            }
            Ok(WorkerCmd::CommitAck) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

impl Backend for LazyPrivateBackend {
    fn call(&self, req: &Request) -> Result<Reply> {
        let session = self.active_session()?;
        session.desktop.call(req)
    }

    fn call_timeout(&self, req: &Request, timeout: Duration) -> Result<Reply> {
        let session = self.active_session()?;
        session.desktop.call_timeout(req, timeout)
    }

    fn sample(&self, region: Option<kmscua::Rect>) -> Result<image::RgbaImage> {
        let session = self.active_session()?;
        session.desktop.sample(region)
    }

    fn shutdown(&self) {
        self.begin_shutdown();
    }

    fn requires_layout_guard(&self) -> bool {
        true
    }

    fn supports_holds(&self) -> bool {
        false
    }

    fn supports_pen(&self) -> bool {
        self.inner.cfg.tablet
    }

    fn types_unicode(&self) -> bool {
        true
    }

    fn handedness(&self) -> Option<Handedness> {
        Some(Handedness::normal("private sway desktop"))
    }

    fn endpoint(&self) -> Endpoint {
        let st = self.inner.state.lock().unwrap();
        match &*st {
            State::Running { session, .. } if session.alive_flag.load(Ordering::Acquire) => {
                session.desktop.endpoint()
            }
            _ => Endpoint::Untracked,
        }
    }

    fn window_count(&self) -> Option<u32> {
        let session = self.active_session().ok()?;
        session.desktop.window_count()
    }

    fn focused(&self) -> Option<Result<String>> {
        Some(self.active_session().and_then(|s| {
            s.desktop.focused().unwrap_or_else(|| Err(anyhow!("private desktop focus unavailable")))
        }))
    }

    fn doctor(&self, buttons: Option<Handedness>) -> String {
        enum Snapshot {
            Active(CommittedSession),
            Failed(Option<PathBuf>, String),
            NotStarted,
        }
        let snap = {
            let st = self.inner.state.lock().unwrap();
            match &*st {
                State::Running { session, .. } => Snapshot::Active(session.clone()),
                State::Failed { dir, error, .. }
                | State::Stopping { reason: StopReason::StickyFailure { dir, error }, .. } => {
                    Snapshot::Failed(dir.clone(), error.clone())
                }
                State::Closed { .. } | State::Stopping { reason: StopReason::Closing, .. } => {
                    Snapshot::Failed(None, "private desktop session is closed".into())
                }
                State::Idle { .. }
                | State::Starting { .. }
                | State::Stopping { reason: StopReason::RollbackToIdle, .. } => Snapshot::NotStarted,
            }
        };

        match snap {
            Snapshot::Active(session) => {
                if !session.alive_flag.load(Ordering::Acquire) {
                    let reason = session
                        .exit_reason
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| "private desktop exited unexpectedly".into());
                    self.retire_failed(reason.clone());
                    return self.format_failed_doctor(Some(&session.dir), &reason, buttons);
                }
                if let Err(pin_err) = session.desktop.verify_live_pin() {
                    let reason = format!("{pin_err:#}");
                    self.retire_failed(reason.clone());
                    return self.format_failed_doctor(Some(&session.dir), &reason, buttons);
                }
                let base_str = session.desktop.doctor(buttons.clone());
                let Ok(mut val) = serde_json::from_str::<Value>(&base_str) else {
                    return self.format_failed_doctor(
                        Some(&session.dir),
                        "failed to encode private desktop doctor report",
                        buttons,
                    );
                };
                if val.get("daemon").is_none_or(Value::is_null) {
                    let detail = val
                        .get("daemon_error")
                        .and_then(Value::as_str)
                        .unwrap_or("private desktop unavailable")
                        .to_owned();
                    self.retire_failed(detail.clone());
                    return self.format_failed_doctor(Some(&session.dir), &detail, buttons);
                }
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("private_lazy".into(), Value::Bool(true));
                    obj.insert("control_path".into(), Value::String(session.control_str.clone()));
                    obj.insert(
                        "run_argv_prefix".into(),
                        json!([session.control_str, session.dir_str, "run", "--"]),
                    );
                }
                serde_json::to_string_pretty(&val).unwrap_or(base_str)
            }
            Snapshot::Failed(dir, err) => self.format_failed_doctor(dir.as_deref(), &err, buttons),
            Snapshot::NotStarted => {
                self.format_failed_doctor(None, "lazy private desktop has not started yet", buttons)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::sync::atomic::AtomicUsize;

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

    fn populate_valid_helper_tree(dir: &Path, with_tablet: bool) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        for exe in ["start", "control"] {
            let p = dir.join(exe);
            std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for m in ["session.py", "pointer.py", "tablet.py"] {
            let p = dir.join(m);
            std::fs::write(&p, "# module\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        if with_tablet {
            let deps = dir.join(".deps");
            std::fs::create_dir_all(&deps).unwrap();
            std::fs::set_permissions(&deps, std::fs::Permissions::from_mode(0o755)).unwrap();
            let so = deps.join("tablet.so");
            std::fs::write(&so, b"ELF").unwrap();
            std::fs::set_permissions(&so, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
    }

    #[test]
    fn size_and_memory_cap_validation_covers_ranges_canonicalization_and_overflow() {
        assert_eq!(parse_lazy_size(None).unwrap(), ("1280x720".into(), 1280, 720));
        assert_eq!(parse_lazy_size(Some("0160X0120")).unwrap(), ("160x120".into(), 160, 120));
        assert_eq!(parse_lazy_size(Some("4096x4096")).unwrap(), ("4096x4096".into(), 4096, 4096));
        for bad_size in [
            "",
            "1280",
            "159x720",
            "1280x119",
            "4097x720",
            "1280x4097",
            "+640x480",
            "640x480x24",
            "999999999999x720",
            "640 x 480",
        ] {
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
    }

    #[test]
    fn posix_quoting_handles_spaces_quotes_and_metacharacters() {
        assert_eq!(posix_shell_quote("/usr/local/bin/control"), "'/usr/local/bin/control'");
        assert_eq!(posix_shell_quote("/tmp/dir with 'quote' $var"), "'/tmp/dir with '\\''quote'\\'' $var'");
    }

    #[test]
    fn helper_discovery_enforces_lookup_order_ownership_modes_and_deps_validation() {
        let uid = std::fs::metadata("/proc/self").unwrap().uid();
        let root = TempDir0700::new("lookup");

        // 1. Installed `<prefix>/bin/cua` -> `<prefix>/lib/kmscua/private-desktop`
        let prefix = root.path().join("prefix");
        let bin_cua = prefix.join("bin/cua");
        std::fs::create_dir_all(bin_cua.parent().unwrap()).unwrap();
        std::fs::write(&bin_cua, b"").unwrap();
        let installed_lib = prefix.join("lib/kmscua/private-desktop");
        populate_valid_helper_tree(&installed_lib, false);
        let found = resolve_helper_dir_with(None, &bin_cua, uid, false).unwrap();
        assert_eq!(found.dir, installed_lib);
        // Missing tablet.so fails when tablet=true:
        assert!(resolve_helper_dir_with(None, &bin_cua, uid, true).is_err());

        // 2. Recognized `<repo>/target/{debug,release}/cua` -> `<repo>/private-desktop`
        let repo = root.path().join("repo");
        let target_cua = repo.join("target/debug/cua");
        std::fs::create_dir_all(target_cua.parent().unwrap()).unwrap();
        std::fs::write(&target_cua, b"").unwrap();
        populate_valid_helper_tree(&repo.join("private-desktop"), true);
        let found_repo = resolve_helper_dir_with(None, &target_cua, uid, true).unwrap();
        assert_eq!(found_repo.dir, repo.join("private-desktop"));

        // Unrecognized custom target dir `<repo>/target/x86_64-unknown-linux-gnu/debug/cua` MUST fail without override!
        let custom_cua = repo.join("target/x86_64-unknown-linux-gnu/debug/cua");
        std::fs::create_dir_all(custom_cua.parent().unwrap()).unwrap();
        std::fs::write(&custom_cua, b"").unwrap();
        assert!(resolve_helper_dir_with(None, &custom_cua, uid, false).is_err());

        // 3. Explicit override with spaces and quotes succeeds when safe, and NEVER falls through when invalid!
        let tricky_ov = root.path().join("my 'custom' helper dir");
        populate_valid_helper_tree(&tricky_ov, false);
        let found_ov = resolve_helper_dir_with(Some(tricky_ov.as_os_str()), &custom_cua, uid, false).unwrap();
        assert_eq!(found_ov.dir, tricky_ov);

        assert!(resolve_helper_dir_with(Some(OsStr::new("")), &target_cua, uid, false).is_err());
        assert!(resolve_helper_dir_with(Some(OsStr::new("relative/dir")), &target_cua, uid, false).is_err());
        assert!(
            resolve_helper_dir_with(Some(root.path().join("missing").as_os_str()), &target_cua, uid, false)
                .is_err(),
            "invalid override must never fall through to checkout helpers"
        );

        // World-writable helper executable or world-writable .deps/usr symlink target is rejected!
        std::fs::set_permissions(tricky_ov.join("start"), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(resolve_helper_dir_with(Some(tricky_ov.as_os_str()), &custom_cua, uid, false).is_err());
        std::fs::set_permissions(tricky_ov.join("start"), std::fs::Permissions::from_mode(0o755)).unwrap();

        let bad_usr = root.path().join("bad-usr");
        std::fs::create_dir_all(&bad_usr).unwrap();
        std::fs::set_permissions(&bad_usr, std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::create_dir_all(tricky_ov.join(".deps")).unwrap();
        std::os::unix::fs::symlink(&bad_usr, tricky_ov.join(".deps/usr")).unwrap();
        assert!(resolve_helper_dir_with(Some(tricky_ov.as_os_str()), &custom_cua, uid, false).is_err());

        // World-writable file or broken symlink *inside* `.deps/usr/lib` must also be rejected!
        std::fs::set_permissions(&bad_usr, std::fs::Permissions::from_mode(0o755)).unwrap();
        let usr_lib = bad_usr.join("lib");
        std::fs::create_dir_all(&usr_lib).unwrap();
        std::fs::set_permissions(&usr_lib, std::fs::Permissions::from_mode(0o755)).unwrap();
        let evil_so = usr_lib.join("libevil.so.1");
        std::fs::write(&evil_so, b"ELF").unwrap();
        std::fs::set_permissions(&evil_so, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(resolve_helper_dir_with(Some(tricky_ov.as_os_str()), &custom_cua, uid, false).is_err());
        std::fs::set_permissions(&evil_so, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&evil_so, usr_lib.join("libevil.so")).unwrap();
        assert!(resolve_helper_dir_with(Some(tricky_ov.as_os_str()), &custom_cua, uid, false).is_ok());
        std::os::unix::fs::symlink(bad_usr.join("missing.so"), usr_lib.join("libbroken.so")).unwrap();
        assert!(resolve_helper_dir_with(Some(tricky_ov.as_os_str()), &custom_cua, uid, false).is_err());
    }

    #[test]
    fn controlled_path_and_trusted_python_reject_writable_dirs_and_shadowing() {
        let uid = std::fs::metadata("/proc/self").unwrap().uid();
        let root = TempDir0700::new("path");
        let writable_dir = root.path().join("writable-bin");
        std::fs::create_dir_all(&writable_dir).unwrap();
        std::fs::set_permissions(&writable_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let safe_user_dir = root.path().join("safe-bin");
        std::fs::create_dir_all(&safe_user_dir).unwrap();
        std::fs::set_permissions(&safe_user_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let raw = std::env::join_paths([Path::new("/tmp"), writable_dir.as_path(), safe_user_dir.as_path()])
            .unwrap();
        let controlled = build_controlled_path_with(uid, Some(&raw));
        let entries: Vec<&str> = controlled.split(':').collect();
        assert!(!entries.contains(&"/tmp"), "controlled PATH included /tmp: {controlled}");
        assert!(
            !entries.contains(&writable_dir.to_str().unwrap()),
            "controlled PATH included world-writable dir: {controlled}"
        );
        let safe_idx = entries
            .iter()
            .position(|e| *e == safe_user_dir.to_str().unwrap())
            .expect("safe user dir should be retained");
        assert!(safe_idx >= 1, "system dirs must precede caller PATH entries: {controlled}");

        // Fake `python3` inside a writable directory (simulating `/tmp/python3`) must be rejected
        // when `/usr/bin/python3` is not used:
        let fake_py = writable_dir.join("python3");
        std::fs::write(&fake_py, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_py, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(validate_dir_components(&writable_dir, uid, true, "python3 parent").is_err());
    }

    #[tokio::test]
    async fn sticky_failure_cleanup_error_surfaces_in_finish_shutdown_and_clean_failure_returns_ok() {
        let root = TempDir0700::new("cleanup-err");

        // Case 1: Fast preflight failure (missing helper dir) stores/joins worker handle and
        // returns Ok(()) from finish_shutdown() because no child cleanup failed.
        let mut cfg_fast = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
        cfg_fast.libdir_override = Some(root.path().join("nonexistent-helpers").into_os_string());
        let backend_fast = LazyPrivateBackend::new(cfg_fast);
        let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);
        let res_fast = backend_fast
            .ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1)))
            .await;
        assert!(res_fast.is_err());
        backend_fast.finish_shutdown().await.expect("clean preflight failure has no cleanup error");

        // Case 2: Startup fails (invalid READY JSON) AND child ignores stdin EOF past shutdown_budget ->
        // transitions to sticky State::Failed while connected, AND finish_shutdown() surfaces the
        // cleanup overrun error!
        let hang_helpers = root.path().join("hang-helpers");
        populate_valid_helper_tree(&hang_helpers, false);
        std::fs::write(
            hang_helpers.join("start"),
            concat!(
                "#!/usr/bin/env python3\n",
                "import os, time\n",
                "os.write(1, b'not-json\\n')\n",
                "os.close(1)\n",
                "time.sleep(0.6)\n",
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
        assert!(err1.message.contains("exceeded"), "turn error missing overrun: {}", err1.message);

        let shut_err = backend_hang
            .finish_shutdown()
            .await
            .expect_err("finish_shutdown must surface sticky State::Failed cleanup_error")
            .to_string();
        assert!(shut_err.contains("exceeded"), "unexpected finish_shutdown error: {shut_err}");
    }

    #[tokio::test]
    async fn wait_worker_done_resolves_immediately_when_sender_drops_without_true() {
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        drop(tx);
        tokio::time::timeout(Duration::from_millis(100), wait_worker_done(&mut rx))
            .await
            .expect("wait_worker_done hung on dropped watch sender");
    }
}
