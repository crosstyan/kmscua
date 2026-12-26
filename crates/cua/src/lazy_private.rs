use std::collections::{HashSet, VecDeque};
use std::ffi::OsStr;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsFd, OwnedFd};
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
    private_desktop::{
        poll_fd_readable, read_bounded_ready_line, set_fd_nonblocking, EmptyReadinessEof,
        ExpectedPrivateSession, PrivateDesktop,
    },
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

#[cfg(test)]
pub fn validate_helper_dir(raw_dir: &Path, uid: u32, tablet: bool) -> Result<ValidatedHelperDir> {
    validate_helper_dir_cancellable(raw_dir, uid, tablet, &|| Ok(()))
}

pub fn validate_helper_dir_cancellable(
    raw_dir: &Path,
    uid: u32,
    tablet: bool,
    check_live: &dyn Fn() -> Result<()>,
) -> Result<ValidatedHelperDir> {
    check_live()?;
    let (dir, leaf_meta) = validate_dir_components(raw_dir, uid, true, "private-desktop helper")?;
    let require_root = is_system_install_path(&dir) || (uid != 0 && leaf_meta.uid() == 0);
    check_owner(&leaf_meta, uid, require_root, &dir)?;

    for exe_name in ["start", "control"] {
        check_live()?;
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
        check_live()?;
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
            check_live()?;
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
                    check_live()?;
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
                        check_live()?;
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
                                validate_deps_subtree_entries(&sub_p, uid, require_root, check_live)?;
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
        check_live()?;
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

fn validate_deps_subtree_entries(
    sub_p: &Path,
    uid: u32,
    require_root: bool,
    check_live: &dyn Fn() -> Result<()>,
) -> Result<()> {
    check_live()?;
    let sub_meta = sub_p.symlink_metadata().with_context(|| format!("stat {}", sub_p.display()))?;
    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
    visited_dirs.insert((sub_meta.dev(), sub_meta.ino()));
    let mut stack = vec![sub_p.to_path_buf()];
    while let Some(cur_dir) = stack.pop() {
        check_live()?;
        let rd = std::fs::read_dir(&cur_dir)
            .with_context(|| format!("read helper .deps directory {}", cur_dir.display()))?;
        for entry in rd {
            check_live()?;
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
                        let _ = validate_dir_components(parent, uid, true, ".deps symlink target parent")?;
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
                if tmeta.is_dir() && visited_dirs.insert((tmeta.dev(), tmeta.ino())) {
                    stack.push(target);
                }
            } else if lmeta.is_dir() {
                ensure!((lmeta.mode() & 0o022) == 0, "writable directory refused in .deps: {}", p.display());
                if visited_dirs.insert((lmeta.dev(), lmeta.ino())) {
                    stack.push(p);
                }
            } else if lmeta.is_file() {
                ensure!((lmeta.mode() & 0o022) == 0, "writable file refused in .deps: {}", p.display());
            } else {
                bail!("unexpected special file in .deps: {}", p.display());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub fn resolve_helper_dir_with(
    override_env: Option<&OsStr>,
    canonical_exe: &Path,
    uid: u32,
    tablet: bool,
) -> Result<ValidatedHelperDir> {
    resolve_helper_dir_cancellable(override_env, canonical_exe, uid, tablet, &|| Ok(()))
}

pub fn resolve_helper_dir_cancellable(
    override_env: Option<&OsStr>,
    canonical_exe: &Path,
    uid: u32,
    tablet: bool,
    check_live: &dyn Fn() -> Result<()>,
) -> Result<ValidatedHelperDir> {
    check_live()?;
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
        return validate_helper_dir_cancellable(ov_path, uid, tablet, check_live)
            .context("invalid KMSCUA_PRIVATE_LIBDIR override");
    }

    if let Some(prefix) = canonical_exe.parent().and_then(Path::parent) {
        let installed = prefix.join("lib/kmscua/private-desktop");
        match installed.symlink_metadata() {
            Ok(_) => {
                return validate_helper_dir_cancellable(&installed, uid, tablet, check_live).with_context(
                    || format!("invalid installed private-desktop helpers at {}", installed.display()),
                );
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
                                return validate_helper_dir_cancellable(
                                    &repo_helper,
                                    uid,
                                    tablet,
                                    check_live,
                                )
                                .with_context(|| {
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

fn build_controlled_path(uid: u32) -> Result<String> {
    let env_path = std::env::var_os("PATH");
    build_controlled_path_with(uid, env_path.as_deref())
}

fn build_controlled_path_with(uid: u32, raw_path: Option<&OsStr>) -> Result<String> {
    let mut dirs: Vec<String> = Vec::new();
    for def in ["/usr/local/bin", "/usr/bin", "/bin"] {
        if let Some(valid) = validate_trusted_path_entry(Path::new(def), uid, true) {
            if !dirs.iter().any(|d| d == &valid) {
                dirs.push(valid);
            }
        }
    }
    ensure!(
        !dirs.is_empty(),
        "no trusted system PATH directories (/usr/local/bin, /usr/bin, /bin) passed ownership/mode validation"
    );
    if let Some(raw) = raw_path {
        for p in std::env::split_paths(raw) {
            if let Some(valid) = validate_trusted_path_entry(&p, uid, false) {
                if !dirs.iter().any(|d| d == &valid) {
                    dirs.push(valid);
                }
            }
        }
    }
    Ok(dirs.join(":"))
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
    pub gen_id: u64,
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
    StickyFailure { dir: Option<PathBuf>, primary_head: String, latest_tail: String },
    Closing,
}

enum State {
    Idle {
        next_gen: u64,
        prev_worker: Option<JoinHandle<()>>,
    },
    JoiningPrev {
        join_rx: tokio::sync::watch::Receiver<bool>,
    },
    Starting {
        gen_id: u64,
        launch_deadline: Instant,
        stop_flag: Arc<AtomicBool>,
        cmd_tx: Option<std::sync::mpsc::Sender<WorkerCmd>>,
        unspawned_done_tx: Option<Arc<tokio::sync::watch::Sender<bool>>>,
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
        wait_deadline: Option<Instant>,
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

struct ReapJob {
    child: Child,
    collector: StderrCollector,
}

#[cfg(test)]
#[derive(Clone)]
struct SyncStageBarrier {
    entered: Arc<std::sync::mpsc::SyncSender<()>>,
    resume: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
}

#[cfg(test)]
impl SyncStageBarrier {
    fn wait(&self) {
        let _ = self.entered.send(());
        let _ = self.resume.lock().unwrap().recv();
    }
}

struct LazyPrivateInner {
    cfg: LazyPrivateConfig,
    closing: AtomicBool,
    state: Mutex<State>,
    reaper: Mutex<Option<std::sync::mpsc::Sender<ReapJob>>>,
    #[cfg(test)]
    pre_worker_spawn_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    post_reaper_pre_child_spawn_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pre_pin_probe_barrier: Mutex<Option<SyncStageBarrier>>,
    #[cfg(test)]
    post_pin_record_barrier: Mutex<Option<SyncStageBarrier>>,
    #[cfg(test)]
    stderr_drain_barrier: Mutex<Option<SyncStageBarrier>>,
}

impl Drop for LazyPrivateInner {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        let handle = {
            let mut st = self.state.lock().unwrap();
            match &mut *st {
                State::Starting { stop_flag, cmd_tx, unspawned_done_tx, worker, .. } => {
                    stop_flag.store(true, Ordering::Release);
                    if let Some(tx) = unspawned_done_tx.take() {
                        let _ = tx.send(true);
                    }
                    if let Some(tx) = cmd_tx.take() {
                        let _ = tx.send(WorkerCmd::Shutdown);
                    }
                    worker.take()
                }
                State::Running { stop_flag, cmd_tx, worker, .. } => {
                    stop_flag.store(true, Ordering::Release);
                    if let Some(tx) = cmd_tx.take() {
                        let _ = tx.send(WorkerCmd::Shutdown);
                    }
                    worker.take()
                }
                State::Stopping { worker, .. } => worker.take(),
                State::Failed { worker, .. } | State::Closed { worker, .. } => worker.take(),
                State::Idle { prev_worker, .. } => prev_worker.take(),
                State::JoiningPrev { .. } => None,
            }
        };
        if let Some(h) = handle {
            if h.thread().id() != thread::current().id() {
                let _ = h.join();
            }
        }
    }
}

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

pub struct LazyPrivateBackend {
    inner: Arc<LazyPrivateInner>,
}

struct PreCommitRollbackGuard {
    inner: Arc<LazyPrivateInner>,
    gen_id: u64,
    worker_spawned: bool,
    armed: bool,
}

impl PreCommitRollbackGuard {
    fn mark_spawned(&mut self) {
        self.worker_spawned = true;
    }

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
        let prev = std::mem::replace(&mut *st, State::Idle { next_gen: self.gen_id, prev_worker: None });
        if let State::Starting {
            gen_id, stop_flag, mut cmd_tx, mut unspawned_done_tx, done_rx, worker, ..
        } = prev
        {
            stop_flag.store(true, Ordering::Release);
            if !self.worker_spawned && worker.is_none() {
                if let Some(tx) = unspawned_done_tx.take() {
                    let _ = tx.send(true);
                }
                // No worker thread owns `done_tx`: restore `Idle` (or `Closed`) directly so a
                // pre-spawn cancellation or dropped future never leaves an unowned `Stopping`!
                *st = if closing {
                    State::Closed { cleanup_error: None, done_rx: None, worker: None }
                } else {
                    State::Idle { next_gen: gen_id.saturating_sub(1), prev_worker: None }
                };
                return;
            }
            if let Some(tx) = cmd_tx.take() {
                let cmd = if closing { WorkerCmd::Shutdown } else { WorkerCmd::Rollback };
                let _ = tx.send(cmd);
            }
            let rb_deadline = Instant::now() + self.inner.cfg.shutdown_budget;
            *st = State::Stopping {
                gen_id,
                wait_deadline: Some(rb_deadline),
                reason: if closing { StopReason::Closing } else { StopReason::RollbackToIdle },
                done_rx,
                worker,
            };
        }
    }
}

struct StderrRing {
    buf: VecDeque<u8>,
    closed: bool,
}

struct StderrCollector {
    ring: Arc<Mutex<StderrRing>>,
    stop_flag: Arc<AtomicBool>,
    hard_stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StderrCollector {
    fn empty() -> Self {
        Self {
            ring: Arc::new(Mutex::new(StderrRing { buf: VecDeque::new(), closed: true })),
            stop_flag: Arc::new(AtomicBool::new(true)),
            hard_stop_flag: Arc::new(AtomicBool::new(true)),
            handle: None,
        }
    }

    fn spawn(mut err_pipe: std::process::ChildStderr) -> std::io::Result<Self> {
        set_fd_nonblocking(err_pipe.as_fd())?;

        let ring = Arc::new(Mutex::new(StderrRing { buf: VecDeque::with_capacity(1024), closed: false }));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let hard_stop_flag = Arc::new(AtomicBool::new(false));
        let ring_bg = ring.clone();
        let stop_bg = stop_flag.clone();
        let hard_bg = hard_stop_flag.clone();

        let handle = thread::Builder::new().name("kmscua-lazy-err".into()).spawn(move || {
            let mut chunk = [0u8; 4096];
            let push_bytes = |ring_ref: &Arc<Mutex<StderrRing>>, data: &[u8]| {
                let mut g = ring_ref.lock().unwrap();
                for &b in data {
                    if g.buf.len() >= MAX_STDERR_TAIL_BYTES {
                        g.buf.pop_front();
                    }
                    g.buf.push_back(b);
                }
            };
            loop {
                if hard_bg.load(Ordering::Acquire) {
                    break;
                }
                if stop_bg.load(Ordering::Acquire) {
                    let mut post_drained = 0usize;
                    let max_post_drain = 64 * 1024;
                    let drain_deadline = Instant::now() + Duration::from_millis(45);
                    while post_drained < max_post_drain
                        && !hard_bg.load(Ordering::Acquire)
                        && Instant::now() < drain_deadline
                    {
                        match err_pipe.read(&mut chunk) {
                            Ok(0) => {
                                ring_bg.lock().unwrap().closed = true;
                                break;
                            }
                            Ok(n) => {
                                post_drained += n;
                                push_bytes(&ring_bg, &chunk[..n]);
                            }
                            Err(_) => break,
                        }
                    }
                    break;
                }
                match poll_fd_readable(err_pipe.as_fd(), WORKER_POLL_SLICE) {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(_) => break,
                }
                let mut slice_bytes = 0usize;
                while slice_bytes < MAX_STDERR_TAIL_BYTES
                    && !hard_bg.load(Ordering::Acquire)
                    && !stop_bg.load(Ordering::Acquire)
                {
                    match err_pipe.read(&mut chunk) {
                        Ok(0) => {
                            ring_bg.lock().unwrap().closed = true;
                            return;
                        }
                        Ok(n) => {
                            slice_bytes += n;
                            push_bytes(&ring_bg, &chunk[..n]);
                        }
                        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => break,
                        Err(_) => {
                            ring_bg.lock().unwrap().closed = true;
                            return;
                        }
                    }
                }
            }
            ring_bg.lock().unwrap().closed = true;
        })?;

        Ok(Self { ring, stop_flag, hard_stop_flag, handle: Some(handle) })
    }

    fn format_tail(&self) -> String {
        format_stderr_ring(&self.ring)
    }

    fn drain_and_join_bounded(&mut self, max_wait: Duration) {
        self.stop_flag.store(true, Ordering::Release);
        let wait_end = Instant::now() + max_wait;
        while Instant::now() < wait_end {
            if self.ring.lock().unwrap().closed {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.hard_stop_flag.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    fn stop_and_join_now(&mut self) {
        self.hard_stop_flag.store(true, Ordering::Release);
        self.stop_flag.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for StderrCollector {
    fn drop(&mut self) {
        self.stop_and_join_now();
    }
}

fn format_stderr_ring(ring: &Arc<Mutex<StderrRing>>) -> String {
    let bytes: Vec<u8> = ring.lock().unwrap().buf.iter().copied().collect();
    if bytes.is_empty() {
        return String::new();
    }
    let lossy = String::from_utf8_lossy(&bytes);
    let parts: Vec<&str> = lossy.split(['\r', '\n']).map(str::trim).filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        String::new()
    } else {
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
}

fn is_echild_error(err: &std::io::Error) -> bool {
    kmscua_desktop::private_desktop::is_echild_os_error(err)
}

fn try_wait_retrying(child: &mut Child) -> std::io::Result<Option<std::process::ExitStatus>> {
    for _ in 0..16 {
        match child.try_wait() {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
    child.try_wait()
}

fn wait_blocking_retrying(child: &mut Child) -> std::io::Result<std::process::ExitStatus> {
    loop {
        match child.wait() {
            Ok(st) => return Ok(st),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn ensure_reaper_sender(
    weak_inner: &Weak<LazyPrivateInner>,
) -> std::io::Result<std::sync::mpsc::Sender<ReapJob>> {
    let Some(inner) = weak_inner.upgrade() else {
        return Err(std::io::Error::other("lazy backend dropped before spawn"));
    };
    let mut slot = inner.reaper.lock().unwrap();
    if let Some(tx) = slot.as_ref() {
        return Ok(tx.clone());
    }
    let (tx, rx) = std::sync::mpsc::channel::<ReapJob>();
    thread::Builder::new().name("kmscua-lazy-reaper".into()).spawn(move || {
        while let Ok(mut job) = rx.recv() {
            loop {
                match wait_blocking_retrying(&mut job.child) {
                    Ok(_) => break,
                    Err(e) if is_echild_error(&e) => break,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(25));
                        if matches!(try_wait_retrying(&mut job.child), Ok(Some(_))) {
                            break;
                        }
                    }
                }
            }
            job.collector.stop_and_join_now();
        }
    })?;
    *slot = Some(tx.clone());
    Ok(tx)
}

fn wait_cooperative_fallback(mut job: ReapJob) {
    // Preserve cooperative stdin-EOF teardown of the Python supervisor instead of killing the
    // cleanup owner; detach stderr collection immediately so pipe writers cannot block reaping.
    job.collector.stop_and_join_now();
    let mut logged_wait_err = false;
    loop {
        match wait_blocking_retrying(&mut job.child) {
            Ok(_) => break,
            Err(e) if is_echild_error(&e) => break,
            Err(e) => {
                if !logged_wait_err {
                    logged_wait_err = true;
                    log::warn!("cooperative fallback wait on private desktop supervisor failed: {e}");
                }
                thread::sleep(Duration::from_millis(25));
                match try_wait_retrying(&mut job.child) {
                    Ok(Some(_)) => break,
                    Err(e2) if is_echild_error(&e2) => break,
                    _ => {}
                }
            }
        }
    }
}

fn try_handoff_to_reaper(
    reaper_tx: Option<&std::sync::mpsc::Sender<ReapJob>>,
    child: Child,
    collector: StderrCollector,
) -> std::result::Result<(), ReapJob> {
    let job = ReapJob { child, collector };
    match reaper_tx {
        Some(tx) => tx.send(job).map_err(|std::sync::mpsc::SendError(rejected)| rejected),
        None => Err(job),
    }
}

fn handoff_to_reaper_or_spawn_fallback(
    reaper_tx: Option<&std::sync::mpsc::Sender<ReapJob>>,
    child: Child,
    collector: StderrCollector,
) {
    if let Err(mut rejected) = try_handoff_to_reaper(reaper_tx, child, collector) {
        rejected.collector.stop_and_join_now();
        let slot = Arc::new(Mutex::new(Some(rejected)));
        let slot_bg = slot.clone();
        if thread::Builder::new()
            .name("kmscua-lazy-coop".into())
            .spawn(move || {
                if let Some(job) = slot_bg.lock().unwrap().take() {
                    wait_cooperative_fallback(job);
                }
            })
            .is_err()
        {
            if let Some(job) = slot.lock().unwrap().take() {
                wait_cooperative_fallback(job);
            }
        }
    }
}

struct OwnedChildGuard {
    child: Option<Child>,
    stdin_writer: Option<ChildStdin>,
    shutdown_budget: Duration,
    reaper_tx: Option<std::sync::mpsc::Sender<ReapJob>>,
}

impl OwnedChildGuard {
    fn new(
        mut child: Child,
        shutdown_budget: Duration,
        reaper_tx: Option<std::sync::mpsc::Sender<ReapJob>>,
    ) -> Self {
        let stdin_writer = child.stdin.take();
        Self { child: Some(child), stdin_writer, shutdown_budget, reaper_tx }
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("child owned by OwnedChildGuard")
    }
}

impl Drop for OwnedChildGuard {
    fn drop(&mut self) {
        drop(self.stdin_writer.take());
        let Some(mut child) = self.child.take() else {
            return;
        };
        let reaper_tx = self.reaper_tx.take();
        let grace = self.shutdown_budget.min(Duration::from_millis(250));
        let deadline = Instant::now() + grace;
        loop {
            match try_wait_retrying(&mut child) {
                Ok(Some(_)) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        handoff_to_reaper_or_spawn_fallback(
                            reaper_tx.as_ref(),
                            child,
                            StderrCollector::empty(),
                        );
                        return;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    if !is_echild_error(&e) {
                        handoff_to_reaper_or_spawn_fallback(
                            reaper_tx.as_ref(),
                            child,
                            StderrCollector::empty(),
                        );
                    }
                    return;
                }
            }
        }
    }
}

#[derive(Clone, Default)]
struct WorkerFailDetail {
    dir: Option<PathBuf>,
    status_head: Option<String>,
    latest_tail: String,
    reconnect_suffix: bool,
}

struct WorkerFinalizerGuard {
    weak_inner: Weak<LazyPrivateInner>,
    gen_id: u64,
    done_tx: Option<Arc<tokio::sync::watch::Sender<bool>>>,
    finalized: bool,
}

impl WorkerFinalizerGuard {
    fn new(
        weak_inner: Weak<LazyPrivateInner>,
        gen_id: u64,
        done_tx: Arc<tokio::sync::watch::Sender<bool>>,
    ) -> Self {
        Self { weak_inner, gen_id, done_tx: Some(done_tx), finalized: false }
    }

    fn complete(
        &mut self,
        detail: Option<WorkerFailDetail>,
        reap_head: Option<String>,
        detach_worker_for_fallback: bool,
        allow_idle_restore: bool,
    ) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        if let Some(tx) = self.done_tx.take() {
            finish_worker_state(
                &self.weak_inner,
                self.gen_id,
                detail,
                reap_head,
                detach_worker_for_fallback,
                allow_idle_restore,
                &tx,
            );
        }
    }
}

impl Drop for WorkerFinalizerGuard {
    fn drop(&mut self) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        let panic_msg = "lazy private desktop supervisor thread panicked".to_owned();
        if let Some(tx) = self.done_tx.take() {
            finish_worker_state(
                &self.weak_inner,
                self.gen_id,
                Some(WorkerFailDetail {
                    dir: None,
                    status_head: Some(panic_msg.clone()),
                    latest_tail: String::new(),
                    reconnect_suffix: false,
                }),
                Some(panic_msg),
                false,
                false,
                &tx,
            );
        }
    }
}

struct ChildCleanupOutcome {
    cleanup_head: Option<String>,
    latest_tail: String,
    deferred_fallback: Option<ReapJob>,
}

/// Single worker-owned child stop/reap routine returning structured `(cleanup_head, latest_tail, deferred_fallback)`.
/// When `reaper_tx` is absent or disconnected at budget timeout / unexpected wait error, returns
/// `deferred_fallback = Some(ReapJob)` so the caller publishes the timeout/error via `finalizer`
/// FIRST (`finish_shutdown()` returns promptly!) and then cooperatively waits on the same worker thread.
fn cleanup_owned_child(
    mut guard: OwnedChildGuard,
    mut collector: StderrCollector,
    context_label: &str,
) -> ChildCleanupOutcome {
    drop(guard.stdin_writer.take());
    let budget = guard.shutdown_budget;
    let reaper_tx = guard.reaper_tx.take();
    let Some(mut child) = guard.child.take() else {
        collector.stop_and_join_now();
        return ChildCleanupOutcome {
            cleanup_head: None,
            latest_tail: collector.format_tail(),
            deferred_fallback: None,
        };
    };
    let deadline = Instant::now() + budget;
    loop {
        match try_wait_retrying(&mut child) {
            Ok(Some(status)) => {
                let left = deadline.saturating_duration_since(Instant::now());
                collector.drain_and_join_bounded(left.min(Duration::from_millis(60)));
                let tail = collector.format_tail();
                let cleanup_head =
                    (!status.success()).then(|| format!("{context_label} exited with {status}"));
                return ChildCleanupOutcome { cleanup_head, latest_tail: tail, deferred_fallback: None };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let pid = child.id();
                    let tail = collector.format_tail();
                    let head = format!(
                        "private desktop supervisor (pid {pid}) exceeded {:.1}s cooperative shutdown budget",
                        budget.as_secs_f32()
                    );
                    let deferred_fallback = try_handoff_to_reaper(reaper_tx.as_ref(), child, collector).err();
                    return ChildCleanupOutcome {
                        cleanup_head: Some(head),
                        latest_tail: tail,
                        deferred_fallback,
                    };
                }
                let left = deadline.saturating_duration_since(Instant::now());
                thread::sleep(left.min(WORKER_POLL_SLICE));
            }
            Err(e) => {
                let tail = collector.format_tail();
                if is_echild_error(&e) {
                    collector.stop_and_join_now();
                    let head = format!(
                        "{context_label}: lost wait ownership of private desktop supervisor (ECHILD)"
                    );
                    return ChildCleanupOutcome {
                        cleanup_head: Some(head),
                        latest_tail: tail,
                        deferred_fallback: None,
                    };
                }
                let head = format!("{context_label}: wait for private desktop supervisor failed: {e}");
                let deferred_fallback = try_handoff_to_reaper(reaper_tx.as_ref(), child, collector).err();
                return ChildCleanupOutcome {
                    cleanup_head: Some(head),
                    latest_tail: tail,
                    deferred_fallback,
                };
            }
        }
    }
}

fn join_worker_handle(handle: JoinHandle<()>) -> std::result::Result<(), String> {
    match handle.join() {
        Ok(()) => Ok(()),
        Err(_) => Err("lazy private desktop supervisor thread panicked".into()),
    }
}

impl LazyPrivateBackend {
    pub fn new(cfg: LazyPrivateConfig) -> Self {
        Self {
            inner: Arc::new(LazyPrivateInner {
                cfg,
                closing: AtomicBool::new(false),
                state: Mutex::new(State::Idle { next_gen: 0, prev_worker: None }),
                reaper: Mutex::new(None),
                #[cfg(test)]
                pre_worker_spawn_hook: Mutex::new(None),
                #[cfg(test)]
                post_reaper_pre_child_spawn_hook: Mutex::new(None),
                #[cfg(test)]
                pre_pin_probe_barrier: Mutex::new(None),
                #[cfg(test)]
                post_pin_record_barrier: Mutex::new(None),
                #[cfg(test)]
                stderr_drain_barrier: Mutex::new(None),
            }),
        }
    }

    pub fn begin_shutdown(&self) {
        self.inner.closing.store(true, Ordering::Release);
        let mut st = self.inner.state.lock().unwrap();
        match &mut *st {
            State::Idle { prev_worker, .. } => {
                let w = prev_worker.take();
                *st = State::Closed { cleanup_error: None, done_rx: None, worker: w };
            }
            State::JoiningPrev { .. } => {}
            State::Starting {
                gen_id,
                launch_deadline,
                stop_flag,
                cmd_tx,
                unspawned_done_tx,
                done_rx,
                worker,
            } => {
                stop_flag.store(true, Ordering::Release);
                if let Some(tx) = cmd_tx.take() {
                    let _ = tx.send(WorkerCmd::Shutdown);
                }
                if worker.is_none() {
                    if let Some(done_tx) = unspawned_done_tx.take() {
                        // No supervisor thread has been spawned for this reservation: finalize to
                        // `Closed` and wake any waiter immediately so `finish_shutdown()` never
                        // reports an unfinalized supervisor!
                        let _ = done_tx.send(true);
                        *st = State::Closed { cleanup_error: None, done_rx: None, worker: None };
                        return;
                    }
                }
                let g = *gen_id;
                let dl = *launch_deadline;
                let rx = done_rx.clone();
                let w = worker.take();
                *st = State::Stopping {
                    gen_id: g,
                    wait_deadline: Some(dl),
                    reason: StopReason::Closing,
                    done_rx: rx,
                    worker: w,
                };
            }
            State::Running { gen_id, stop_flag, cmd_tx, done_rx, worker, .. } => {
                let g = *gen_id;
                stop_flag.store(true, Ordering::Release);
                if let Some(tx) = cmd_tx.take() {
                    let _ = tx.send(WorkerCmd::Shutdown);
                }
                let rx = done_rx.clone();
                let w = worker.take();
                *st = State::Stopping {
                    gen_id: g,
                    wait_deadline: None,
                    reason: StopReason::Closing,
                    done_rx: rx,
                    worker: w,
                };
            }
            State::Stopping { reason, .. } => {
                *reason = StopReason::Closing;
            }
            State::Failed { .. } | State::Closed { .. } => {}
        }
    }

    pub async fn finish_shutdown(&self) -> Result<()> {
        self.begin_shutdown();
        // If a previous worker join task was in progress, await its completion first.
        let join_prev_rx = {
            let st = self.inner.state.lock().unwrap();
            match &*st {
                State::JoiningPrev { join_rx, .. } => Some(join_rx.clone()),
                _ => None,
            }
        };
        let mut sender_lost = false;
        if let Some(mut jrx) = join_prev_rx {
            if !wait_worker_done(&mut jrx).await {
                sender_lost = true;
            }
            self.begin_shutdown();
        }
        let wait_rx = {
            let st = self.inner.state.lock().unwrap();
            match &*st {
                State::Stopping { done_rx, .. } | State::Starting { done_rx, .. } => Some(done_rx.clone()),
                State::Failed { done_rx, .. } | State::Closed { done_rx, .. } => done_rx.clone(),
                State::Idle { .. } | State::JoiningPrev { .. } | State::Running { .. } => None,
            }
        };
        if let Some(mut rx) = wait_rx {
            if !wait_worker_done(&mut rx).await {
                sender_lost = true;
            }
        }
        let (worker, mut err_msg) = {
            let mut st = self.inner.state.lock().unwrap();
            match &mut *st {
                State::Closed { cleanup_error, worker, .. } | State::Failed { cleanup_error, worker, .. } => {
                    (worker.take(), cleanup_error.clone())
                }
                State::Stopping { worker, .. } | State::Starting { worker, .. } => {
                    let w = worker.take();
                    let lost_msg =
                        "lazy private desktop supervisor terminated without finalizing shutdown".to_owned();
                    *st =
                        State::Closed { cleanup_error: Some(lost_msg.clone()), done_rx: None, worker: None };
                    (w, Some(lost_msg))
                }
                State::Idle { prev_worker, .. } => (prev_worker.take(), None),
                State::JoiningPrev { .. } => {
                    let lost_msg =
                        "lazy private desktop previous worker join terminated unexpectedly".to_owned();
                    *st =
                        State::Closed { cleanup_error: Some(lost_msg.clone()), done_rx: None, worker: None };
                    (None, Some(lost_msg))
                }
                State::Running { worker, .. } => (worker.take(), None),
            }
        };
        if sender_lost && err_msg.is_none() {
            err_msg = Some("lazy private desktop supervisor channel closed before completion".into());
        }
        let mut join_err: Option<String> = None;
        if let Some(handle) = worker {
            match tokio::task::spawn_blocking(move || join_worker_handle(handle)).await {
                Ok(Ok(())) => {}
                Ok(Err(pe)) => join_err = Some(pe),
                Err(je) => join_err = Some(format!("join lazy private supervisor thread failed: {je}")),
            }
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
        if let Some(e) = post_err.or(join_err) {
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
                    wait_deadline: None,
                    reason: StopReason::StickyFailure {
                        dir,
                        primary_head: cause,
                        latest_tail: String::new(),
                    },
                    done_rx: rx,
                    worker: w,
                };
            }
            _ => {}
        }
    }

    pub fn is_committed_pin_still_live_fast(&self, pin_id: (u64, u64)) -> bool {
        let st = self.inner.state.lock().unwrap();
        match &*st {
            State::Running { gen_id, session, .. } => {
                *gen_id == session.gen_id
                    && session.desktop.socket_pin_id() == pin_id
                    && session.alive_flag.load(Ordering::Acquire)
            }
            _ => false,
        }
    }

    pub fn observe_committed_pin(&self, pin_id: (u64, u64)) -> CommittedPinObservation {
        let (expected_gen, session) = {
            let st = self.inner.state.lock().unwrap();
            match &*st {
                State::Running { gen_id, session, .. } if *gen_id == session.gen_id => {
                    if !session.alive_flag.load(Ordering::Acquire) {
                        let reason = session
                            .exit_reason
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| "private desktop exited during request".into());
                        return CommittedPinObservation::Exited(reason);
                    }
                    (*gen_id, session.clone())
                }
                State::Failed { error, .. } => {
                    return CommittedPinObservation::Exited(error.clone());
                }
                State::Stopping {
                    reason: StopReason::StickyFailure { primary_head, latest_tail, .. },
                    ..
                } => {
                    return CommittedPinObservation::Exited(format_sticky_error_parts(
                        primary_head,
                        None,
                        None,
                        latest_tail,
                        false,
                    ));
                }
                _ => return CommittedPinObservation::Exited("private desktop exited during request".into()),
            }
        };
        if session.desktop.socket_pin_id() != pin_id {
            return CommittedPinObservation::Replaced;
        }
        match session.desktop.check_live_pin_status() {
            kmscua_desktop::backend::PrivatePinStatus::Replaced => CommittedPinObservation::Replaced,
            kmscua_desktop::backend::PrivatePinStatus::Missing => CommittedPinObservation::Missing,
            kmscua_desktop::backend::PrivatePinStatus::Indeterminate(detail) => {
                CommittedPinObservation::Indeterminate(detail)
            }
            kmscua_desktop::backend::PrivatePinStatus::Matching(cur_id) if cur_id == pin_id => {
                let st = self.inner.state.lock().unwrap();
                match &*st {
                    State::Running { gen_id, session: cur_sess, .. }
                        if *gen_id == expected_gen
                            && cur_sess.gen_id == expected_gen
                            && cur_sess.alive_flag.load(Ordering::Acquire) =>
                    {
                        CommittedPinObservation::Live
                    }
                    _ => {
                        let reason = session
                            .exit_reason
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| "private desktop exited during request".into());
                        CommittedPinObservation::Exited(reason)
                    }
                }
            }
            kmscua_desktop::backend::PrivatePinStatus::Matching(_) => CommittedPinObservation::Replaced,
        }
    }

    pub fn current_indeterminate_doctor(&self, detail: &str, buttons: Option<Handedness>) -> String {
        let dir = {
            let st = self.inner.state.lock().unwrap();
            match &*st {
                State::Running { session, .. } => Some(session.dir.clone()),
                State::Failed { dir, .. }
                | State::Stopping { reason: StopReason::StickyFailure { dir, .. }, .. } => dir.clone(),
                _ => None,
            }
        };
        self.format_failed_doctor(dir.as_deref(), detail, buttons)
    }

    pub fn current_failed_doctor(&self, buttons: Option<Handedness>) -> String {
        let (dir, err) = {
            let st = self.inner.state.lock().unwrap();
            match &*st {
                State::Failed { dir, error, .. } => (dir.clone(), error.clone()),
                State::Stopping {
                    reason: StopReason::StickyFailure { dir, primary_head, latest_tail },
                    ..
                } => (dir.clone(), format_sticky_error_parts(primary_head, None, None, latest_tail, false)),
                State::Running { session, .. } => {
                    (Some(session.dir.clone()), "cannot verify private desktop socket pin".into())
                }
                _ => (None, "private desktop session unavailable".into()),
            }
        };
        self.format_failed_doctor(dir.as_deref(), &err, buttons)
    }

    pub fn empty_screen_hint_for_pin(&self, expected_pin: Option<(u64, u64)>) -> Option<String> {
        let (expected_gen, session) = {
            let st = self.inner.state.lock().unwrap();
            match &*st {
                State::Running { gen_id, session, .. }
                    if *gen_id == session.gen_id && session.alive_flag.load(Ordering::Acquire) =>
                {
                    (*gen_id, session.clone())
                }
                _ => return None,
            }
        };
        if let Some(want) = expected_pin {
            if session.desktop.socket_pin_id() != want {
                return None;
            }
        }
        if !matches!(
            session.desktop.check_live_pin_status(),
            kmscua_desktop::backend::PrivatePinStatus::Matching(_)
        ) {
            return None;
        }
        if !self.is_committed_pin_still_live_fast(session.desktop.socket_pin_id())
            || session.gen_id != expected_gen
        {
            return None;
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
                State::Failed { error, .. } => {
                    bail!("{error}");
                }
                State::Stopping {
                    reason: StopReason::StickyFailure { primary_head, latest_tail, .. },
                    ..
                } => {
                    let msg = format_sticky_error_parts(primary_head, None, None, latest_tail, false);
                    bail!("{msg}");
                }
                State::Closed { .. } | State::Stopping { reason: StopReason::Closing, .. } => {
                    bail!("private desktop session is closed");
                }
                State::Idle { .. }
                | State::JoiningPrev { .. }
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
        match session.desktop.check_live_pin_status() {
            kmscua_desktop::backend::PrivatePinStatus::Matching(_) => Ok(session),
            kmscua_desktop::backend::PrivatePinStatus::Replaced => {
                let msg = "private session replaced".to_owned();
                self.retire_failed(msg.clone());
                bail!("{msg}");
            }
            kmscua_desktop::backend::PrivatePinStatus::Missing => {
                let msg = "private desktop control socket disappeared".to_owned();
                self.retire_failed(msg.clone());
                bail!("{msg}");
            }
            kmscua_desktop::backend::PrivatePinStatus::Indeterminate(detail) => {
                // Transient filesystem metadata failure: refuse input/capture on this call WITHOUT
                // tearing down the live desktop!
                bail!("cannot verify private desktop socket pin: {detail}");
            }
        }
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
        // Allocate ONE absolute deadline for this admission turn so waiting on rollback or
        // previous-worker join never resets a fresh 45s budget.
        let turn_deadline = Instant::now() + self.inner.cfg.launch_timeout;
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
                WaitJoinPrev {
                    join_rx: tokio::sync::watch::Receiver<bool>,
                },
                WaitRollback {
                    wait_gen: u64,
                    wait_rx: tokio::sync::watch::Receiver<bool>,
                    wait_deadline: Instant,
                },
                TimedOutBeforeSpawn(String),
                Reserved {
                    gen_id: u64,
                    launch_deadline: Instant,
                    stop_flag: Arc<AtomicBool>,
                    cmd_rx: std::sync::mpsc::Receiver<WorkerCmd>,
                    done_tx: Arc<tokio::sync::watch::Sender<bool>>,
                },
            }

            let step = {
                let mut st = self.inner.state.lock().unwrap();
                if self.inner.closing.load(Ordering::Acquire) {
                    return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                }
                match &mut *st {
                    State::Running { session, .. } => Step::AlreadyRunning(session.clone()),
                    State::Failed { error, .. } => Step::AlreadyFailed(error.clone()),
                    State::Stopping {
                        reason: StopReason::StickyFailure { primary_head, latest_tail, .. },
                        ..
                    } => Step::AlreadyFailed(format_sticky_error_parts(
                        primary_head,
                        None,
                        None,
                        latest_tail,
                        false,
                    )),
                    State::Closed { .. } | State::Stopping { reason: StopReason::Closing, .. } => {
                        return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                    }
                    State::JoiningPrev { join_rx, .. } => Step::WaitJoinPrev { join_rx: join_rx.clone() },
                    State::Stopping {
                        gen_id,
                        wait_deadline,
                        reason: StopReason::RollbackToIdle,
                        done_rx,
                        ..
                    } => {
                        let rb_dl = wait_deadline
                            .unwrap_or_else(|| Instant::now() + self.inner.cfg.shutdown_budget)
                            .min(turn_deadline);
                        Step::WaitRollback {
                            wait_gen: *gen_id,
                            wait_rx: done_rx.clone(),
                            wait_deadline: rb_dl,
                        }
                    }
                    State::Starting { gen_id, launch_deadline, done_rx, .. } => Step::WaitRollback {
                        wait_gen: *gen_id,
                        wait_rx: done_rx.clone(),
                        wait_deadline: (*launch_deadline).min(turn_deadline),
                    },
                    State::Idle { next_gen, prev_worker } => {
                        if let Some(old_h) = prev_worker.take() {
                            // Join `prev_worker` inside an owned `JoiningPrev` background task so
                            // cancelling or dropping a retry mid-join never leaks `old_h` or
                            // leaves an unspawned `Starting`/`Stopping` state!
                            let saved_gen = *next_gen;
                            let (join_tx, join_rx) = tokio::sync::watch::channel(false);
                            *st = State::JoiningPrev { join_rx: join_rx.clone() };
                            let inner_bg = self.inner.clone();
                            tokio::task::spawn_blocking(move || {
                                let res = join_worker_handle(old_h);
                                let closing = inner_bg.closing.load(Ordering::Acquire);
                                let mut gst = inner_bg.state.lock().unwrap();
                                if matches!(&*gst, State::JoiningPrev { .. }) {
                                    *gst = match res {
                                        Ok(()) => {
                                            if closing {
                                                State::Closed {
                                                    cleanup_error: None,
                                                    done_rx: None,
                                                    worker: None,
                                                }
                                            } else {
                                                State::Idle { next_gen: saved_gen, prev_worker: None }
                                            }
                                        }
                                        Err(pe) => {
                                            if closing {
                                                State::Closed {
                                                    cleanup_error: Some(pe),
                                                    done_rx: None,
                                                    worker: None,
                                                }
                                            } else {
                                                State::Failed {
                                                    dir: None,
                                                    error: pe.clone(),
                                                    cleanup_error: Some(pe),
                                                    done_rx: None,
                                                    worker: None,
                                                }
                                            }
                                        }
                                    };
                                }
                                drop(gst);
                                let _ = join_tx.send(true);
                            });
                            Step::WaitJoinPrev { join_rx }
                        } else if Instant::now() >= turn_deadline {
                            let msg = "timed out starting lazy private desktop".to_owned();
                            *st = State::Failed {
                                dir: None,
                                error: msg.clone(),
                                cleanup_error: None,
                                done_rx: None,
                                worker: None,
                            };
                            Step::TimedOutBeforeSpawn(msg)
                        } else {
                            let gen_id = *next_gen + 1;
                            let stop_flag = Arc::new(AtomicBool::new(false));
                            let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
                            let (raw_done_tx, done_rx) = tokio::sync::watch::channel(false);
                            let done_tx = Arc::new(raw_done_tx);
                            *st = State::Starting {
                                gen_id,
                                launch_deadline: turn_deadline,
                                stop_flag: stop_flag.clone(),
                                cmd_tx: Some(cmd_tx),
                                unspawned_done_tx: Some(done_tx.clone()),
                                done_rx,
                                worker: None,
                            };
                            Step::Reserved {
                                gen_id,
                                launch_deadline: turn_deadline,
                                stop_flag,
                                cmd_rx,
                                done_tx,
                            }
                        }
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
                Step::AlreadyFailed(error) | Step::TimedOutBeforeSpawn(error) => {
                    if tool_name == "doctor" {
                        return Ok(LazyAdmission::FailedDiagnostic);
                    }
                    return Err(rmcp::ErrorData::internal_error(error, None));
                }
                Step::WaitJoinPrev { mut join_rx } => {
                    let mut shut = shutdown_rx.clone();
                    tokio::select! {
                        biased;
                        _ = &mut ct_fut => {
                            return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                        }
                        _ = wait_for_true(&mut shut) => {
                            return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                        }
                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(turn_deadline)) => {
                            let msg = "timed out waiting for previous lazy supervisor cleanup".to_owned();
                            if tool_name == "doctor" {
                                return Ok(LazyAdmission::FailedDiagnostic);
                            }
                            return Err(rmcp::ErrorData::internal_error(msg, None));
                        }
                        done_ok = wait_worker_done(&mut join_rx) => {
                            if !done_ok {
                                let msg = "previous lazy supervisor join channel closed unexpectedly".to_owned();
                                let mut st = self.inner.state.lock().unwrap();
                                *st = State::Failed {
                                    dir: None,
                                    error: msg.clone(),
                                    cleanup_error: Some(msg.clone()),
                                    done_rx: None,
                                    worker: None,
                                };
                                if tool_name == "doctor" {
                                    return Ok(LazyAdmission::FailedDiagnostic);
                                }
                                return Err(rmcp::ErrorData::internal_error(msg, None));
                            }
                            continue;
                        }
                    }
                }
                Step::WaitRollback { wait_gen, mut wait_rx, wait_deadline } => {
                    let mut shut = shutdown_rx.clone();
                    tokio::select! {
                        biased;
                        _ = &mut ct_fut => {
                            return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                        }
                        _ = wait_for_true(&mut shut) => {
                            return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                        }
                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(wait_deadline)) => {
                            let msg = "timed out waiting for previous lazy private desktop startup/rollback".to_owned();
                            {
                                let mut st = self.inner.state.lock().unwrap();
                                fail_starting_or_rollback_locked(&mut st, wait_gen, None, msg.clone());
                            }
                            if tool_name == "doctor" {
                                return Ok(LazyAdmission::FailedDiagnostic);
                            }
                            return Err(rmcp::ErrorData::internal_error(msg, None));
                        }
                        _ = wait_worker_done(&mut wait_rx) => {
                            let mut st = self.inner.state.lock().unwrap();
                            if matches!(&*st, State::Starting { gen_id: g, .. } | State::Stopping { gen_id: g, .. } if *g == wait_gen) {
                                let prev = std::mem::replace(&mut *st, State::Idle { next_gen: wait_gen, prev_worker: None });
                                let w = match prev {
                                    State::Starting { worker, .. } | State::Stopping { worker, .. } => worker,
                                    _ => None,
                                };
                                *st = State::Failed {
                                    dir: None,
                                    error: "lazy private desktop worker terminated without finalizing state".into(),
                                    cleanup_error: Some("lazy private desktop worker terminated without finalizing state".into()),
                                    done_rx: Some(wait_rx),
                                    worker: w,
                                };
                            }
                            continue;
                        }
                    }
                }
                Step::Reserved { gen_id, launch_deadline, stop_flag, cmd_rx, done_tx } => {
                    // Zero `.await` points between `Step::Reserved` and `thread::spawn`!
                    let mut rollback_guard = PreCommitRollbackGuard {
                        inner: self.inner.clone(),
                        gen_id,
                        worker_spawned: false,
                        armed: true,
                    };
                    #[cfg(test)]
                    {
                        let hook = self.inner.pre_worker_spawn_hook.lock().unwrap().take();
                        if let Some(f) = hook {
                            f();
                        }
                    }
                    if ct_cancelled() {
                        return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                    }
                    if self.inner.closing.load(Ordering::Acquire) || *shutdown_rx.borrow() {
                        return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                    }
                    if Instant::now() >= launch_deadline {
                        let msg = "timed out starting lazy private desktop".to_owned();
                        {
                            let mut st = self.inner.state.lock().unwrap();
                            let _ = done_tx.send(true);
                            *st = if self.inner.closing.load(Ordering::Acquire) {
                                State::Closed { cleanup_error: None, done_rx: None, worker: None }
                            } else {
                                State::Failed {
                                    dir: None,
                                    error: msg.clone(),
                                    cleanup_error: None,
                                    done_rx: None,
                                    worker: None,
                                }
                            };
                        }
                        rollback_guard.disarm();
                        if tool_name == "doctor" {
                            return Ok(LazyAdmission::FailedDiagnostic);
                        }
                        return Err(rmcp::ErrorData::internal_error(msg, None));
                    }

                    let (cand_tx, cand_rx) = tokio::sync::oneshot::channel::<
                        std::result::Result<CommittedSession, StartFailure>,
                    >();
                    // Atomically claim worker-spawn ownership and publish the thread handle under
                    // `state.lock()` so `begin_shutdown()` either finalized the unspawned
                    // reservation cleanly OR waits on the spawned worker's `WorkerFinalizerGuard`.
                    {
                        let mut st = self.inner.state.lock().unwrap();
                        if self.inner.closing.load(Ordering::Acquire) || *shutdown_rx.borrow() {
                            return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                        }
                        let can_spawn = match &mut *st {
                            State::Starting { gen_id: g, unspawned_done_tx, .. } if *g == gen_id => {
                                unspawned_done_tx.take().is_some()
                            }
                            _ => false,
                        };
                        if !can_spawn {
                            return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                        }
                        let weak_inner = Arc::downgrade(&self.inner);
                        let cfg = self.inner.cfg.clone();
                        let done_tx_worker = done_tx.clone();
                        match thread::Builder::new().name("kmscua-lazy-private".into()).spawn(move || {
                            run_worker(
                                weak_inner,
                                gen_id,
                                launch_deadline,
                                cfg,
                                stop_flag,
                                cmd_rx,
                                cand_tx,
                                done_tx_worker,
                            );
                        }) {
                            Ok(h) => {
                                rollback_guard.mark_spawned();
                                if let State::Starting { gen_id: g, worker, .. } = &mut *st {
                                    if *g == gen_id {
                                        *worker = Some(h);
                                    }
                                }
                            }
                            Err(e) => {
                                let msg = format!("failed to spawn lazy private supervisor thread: {e}");
                                let _ = done_tx.send(true);
                                rollback_guard.disarm();
                                *st = if self.inner.closing.load(Ordering::Acquire) {
                                    State::Closed { cleanup_error: None, done_rx: None, worker: None }
                                } else {
                                    State::Failed {
                                        dir: None,
                                        error: msg.clone(),
                                        cleanup_error: None,
                                        done_rx: None,
                                        worker: None,
                                    }
                                };
                                if tool_name == "doctor" {
                                    return Ok(LazyAdmission::FailedDiagnostic);
                                }
                                return Err(rmcp::ErrorData::internal_error(msg, None));
                            }
                        }
                    }

                    let mut shut = shutdown_rx.clone();
                    enum CandSelect {
                        Cancelled,
                        ShuttingDown,
                        TimedOut,
                        Ready(
                            std::result::Result<
                                std::result::Result<CommittedSession, StartFailure>,
                                tokio::sync::oneshot::error::RecvError,
                            >,
                        ),
                    }
                    let cand_sel = tokio::select! {
                        biased;
                        _ = &mut ct_fut => CandSelect::Cancelled,
                        _ = wait_for_true(&mut shut) => CandSelect::ShuttingDown,
                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(launch_deadline)) => CandSelect::TimedOut,
                        res = cand_rx => CandSelect::Ready(res),
                    };

                    let cand_outcome = match cand_sel {
                        CandSelect::Cancelled => {
                            return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                        }
                        CandSelect::ShuttingDown => {
                            return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                        }
                        CandSelect::TimedOut => {
                            let msg = "timed out waiting for private desktop readiness".to_owned();
                            {
                                let mut st = self.inner.state.lock().unwrap();
                                fail_starting_or_rollback_locked(&mut st, gen_id, None, msg.clone());
                            }
                            rollback_guard.disarm();
                            if tool_name == "doctor" {
                                return Ok(LazyAdmission::FailedDiagnostic);
                            }
                            return Err(rmcp::ErrorData::internal_error(msg, None));
                        }
                        CandSelect::Ready(r) => r,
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
                                fail_starting_or_rollback_locked(&mut st, gen_id, None, msg.clone());
                            }
                            rollback_guard.disarm();
                            if tool_name == "doctor" {
                                return Ok(LazyAdmission::FailedDiagnostic);
                            }
                            return Err(rmcp::ErrorData::internal_error(msg, None));
                        }
                        Ok(Err(fail)) => {
                            // Worker already recorded sticky primary failure under generation lock.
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
                            // Verify live socket pin off the executor BEFORE taking the state mutex,
                            // AND record any confirmed Missing/Replaced/Indeterminate failure inside
                            // the probe under the matching still-`Starting` generation BEFORE
                            // returning (letting an earlier cancellation that already moved to
                            // `Stopping { RollbackToIdle }` win)!
                            let desk_for_pin = candidate.desktop.clone();
                            let inner_for_pin = self.inner.clone();
                            let dir_for_pin = candidate.dir.clone();
                            let mut pin_task = tokio::task::spawn_blocking(move || {
                                #[cfg(test)]
                                {
                                    let b = inner_for_pin.pre_pin_probe_barrier.lock().unwrap().take();
                                    if let Some(bar) = b {
                                        bar.wait();
                                    }
                                }
                                let st_pin = desk_for_pin.check_live_pin_status();
                                let fail_msg_opt = match &st_pin {
                                    kmscua_desktop::backend::PrivatePinStatus::Matching(_) => None,
                                    kmscua_desktop::backend::PrivatePinStatus::Replaced => Some(
                                        "private desktop pin invalid before commit: private session replaced"
                                            .to_owned(),
                                    ),
                                    kmscua_desktop::backend::PrivatePinStatus::Missing => Some(
                                        "private desktop pin invalid before commit: private desktop control socket disappeared"
                                            .to_owned(),
                                    ),
                                    kmscua_desktop::backend::PrivatePinStatus::Indeterminate(detail) => {
                                        Some(format!("private desktop pin invalid before commit: {detail}"))
                                    }
                                };
                                if let Some(ref msg) = fail_msg_opt {
                                    let mut st = inner_for_pin.state.lock().unwrap();
                                    // Record ONLY if this generation is STILL in `State::Starting`
                                    // (so an earlier caller cancellation that already transitioned
                                    // `Starting -> Stopping { RollbackToIdle }` wins cleanly!).
                                    if matches!(&*st, State::Starting { gen_id: g, .. } if *g == gen_id) {
                                        fail_starting_or_rollback_locked(
                                            &mut st,
                                            gen_id,
                                            Some(dir_for_pin.clone()),
                                            msg.clone(),
                                        );
                                    }
                                }
                                #[cfg(test)]
                                {
                                    let b = inner_for_pin.post_pin_record_barrier.lock().unwrap().take();
                                    if let Some(bar) = b {
                                        bar.wait();
                                    }
                                }
                                st_pin
                            });
                            let mut shut_pin = shutdown_rx.clone();
                            enum PinSelect {
                                Cancelled,
                                ShuttingDown,
                                TimedOut,
                                Done(
                                    std::result::Result<
                                        kmscua_desktop::backend::PrivatePinStatus,
                                        tokio::task::JoinError,
                                    >,
                                ),
                            }
                            let pin_sel = tokio::select! {
                                biased;
                                res = &mut pin_task => PinSelect::Done(res),
                                _ = &mut ct_fut => PinSelect::Cancelled,
                                _ = wait_for_true(&mut shut_pin) => PinSelect::ShuttingDown,
                                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(launch_deadline)) => PinSelect::TimedOut,
                            };
                            let pin_status = match pin_sel {
                                PinSelect::Cancelled => {
                                    return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                                }
                                PinSelect::ShuttingDown => {
                                    return Err(rmcp::ErrorData::internal_error(
                                        "server shutting down",
                                        None,
                                    ));
                                }
                                PinSelect::TimedOut => {
                                    let msg = "timed out verifying private desktop socket pin".to_owned();
                                    {
                                        let mut st = self.inner.state.lock().unwrap();
                                        fail_starting_or_rollback_locked(
                                            &mut st,
                                            gen_id,
                                            Some(candidate.dir.clone()),
                                            msg.clone(),
                                        );
                                    }
                                    rollback_guard.disarm();
                                    if tool_name == "doctor" {
                                        return Ok(LazyAdmission::FailedDiagnostic);
                                    }
                                    return Err(rmcp::ErrorData::internal_error(msg, None));
                                }
                                PinSelect::Done(Ok(st_pin)) => st_pin,
                                PinSelect::Done(Err(je)) => {
                                    let msg = format!("private desktop pin check task failed: {je}");
                                    {
                                        let mut st = self.inner.state.lock().unwrap();
                                        fail_starting_or_rollback_locked(
                                            &mut st,
                                            gen_id,
                                            Some(candidate.dir.clone()),
                                            msg.clone(),
                                        );
                                    }
                                    rollback_guard.disarm();
                                    if tool_name == "doctor" {
                                        return Ok(LazyAdmission::FailedDiagnostic);
                                    }
                                    return Err(rmcp::ErrorData::internal_error(msg, None));
                                }
                            };
                            // Record an established pin failure BEFORE checking late cancellation so a
                            // genuine missing/replaced socket is never silently rolled back to Idle!
                            match pin_status {
                                kmscua_desktop::backend::PrivatePinStatus::Matching(_) => {}
                                kmscua_desktop::backend::PrivatePinStatus::Replaced => {
                                    let msg =
                                        "private desktop pin invalid before commit: private session replaced"
                                            .to_owned();
                                    {
                                        let mut st = self.inner.state.lock().unwrap();
                                        fail_starting_or_rollback_locked(
                                            &mut st,
                                            gen_id,
                                            Some(candidate.dir.clone()),
                                            msg.clone(),
                                        );
                                    }
                                    rollback_guard.disarm();
                                    if ct_cancelled() {
                                        return Err(rmcp::ErrorData::internal_error(
                                            "request cancelled",
                                            None,
                                        ));
                                    }
                                    if tool_name == "doctor" {
                                        return Ok(LazyAdmission::FailedDiagnostic);
                                    }
                                    return Err(rmcp::ErrorData::internal_error(msg, None));
                                }
                                kmscua_desktop::backend::PrivatePinStatus::Missing => {
                                    let msg = "private desktop pin invalid before commit: private desktop control socket disappeared".to_owned();
                                    {
                                        let mut st = self.inner.state.lock().unwrap();
                                        fail_starting_or_rollback_locked(
                                            &mut st,
                                            gen_id,
                                            Some(candidate.dir.clone()),
                                            msg.clone(),
                                        );
                                    }
                                    rollback_guard.disarm();
                                    if ct_cancelled() {
                                        return Err(rmcp::ErrorData::internal_error(
                                            "request cancelled",
                                            None,
                                        ));
                                    }
                                    if tool_name == "doctor" {
                                        return Ok(LazyAdmission::FailedDiagnostic);
                                    }
                                    return Err(rmcp::ErrorData::internal_error(msg, None));
                                }
                                kmscua_desktop::backend::PrivatePinStatus::Indeterminate(detail) => {
                                    let msg = format!("private desktop pin invalid before commit: {detail}");
                                    {
                                        let mut st = self.inner.state.lock().unwrap();
                                        fail_starting_or_rollback_locked(
                                            &mut st,
                                            gen_id,
                                            Some(candidate.dir.clone()),
                                            msg.clone(),
                                        );
                                    }
                                    rollback_guard.disarm();
                                    if ct_cancelled() {
                                        return Err(rmcp::ErrorData::internal_error(
                                            "request cancelled",
                                            None,
                                        ));
                                    }
                                    if tool_name == "doctor" {
                                        return Ok(LazyAdmission::FailedDiagnostic);
                                    }
                                    return Err(rmcp::ErrorData::internal_error(msg, None));
                                }
                            }
                            if ct_cancelled() {
                                return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                            }
                            if self.inner.closing.load(Ordering::Acquire) || *shutdown_rx.borrow() {
                                return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                            }
                            if Instant::now() >= launch_deadline {
                                let msg = "timed out before committing private desktop session".to_owned();
                                {
                                    let mut st = self.inner.state.lock().unwrap();
                                    fail_starting_or_rollback_locked(
                                        &mut st,
                                        gen_id,
                                        Some(candidate.dir.clone()),
                                        msg.clone(),
                                    );
                                }
                                rollback_guard.disarm();
                                if tool_name == "doctor" {
                                    return Ok(LazyAdmission::FailedDiagnostic);
                                }
                                return Err(rmcp::ErrorData::internal_error(msg, None));
                            }

                            // Commit synchronously under state lock with ZERO filesystem I/O and ZERO awaits!
                            let mut st = self.inner.state.lock().unwrap();
                            if ct_cancelled() {
                                return Err(rmcp::ErrorData::internal_error("request cancelled", None));
                            }
                            if self.inner.closing.load(Ordering::Acquire) || *shutdown_rx.borrow() {
                                return Err(rmcp::ErrorData::internal_error("server shutting down", None));
                            }
                            if Instant::now() >= launch_deadline {
                                let msg = "timed out before committing private desktop session".to_owned();
                                fail_starting_or_rollback_locked(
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
                            if !candidate.alive_flag.load(Ordering::Acquire) {
                                let msg = candidate
                                    .exit_reason
                                    .lock()
                                    .unwrap()
                                    .clone()
                                    .unwrap_or_else(|| "private desktop exited before commit".into());
                                fail_starting_or_rollback_locked(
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
                            if !matches!(&*st, State::Starting { gen_id: g, .. } if *g == gen_id) {
                                return Err(rmcp::ErrorData::internal_error(
                                    "lazy session state changed before commit",
                                    None,
                                ));
                            }
                            let do_commit = commit_fn.take().expect("commit closure consumed once");
                            if let Err(ep_err) = do_commit(&candidate.desktop) {
                                let msg = format!("private desktop endpoint commit failed: {ep_err:#}");
                                fail_starting_or_rollback_locked(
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

                            let prev = std::mem::replace(
                                &mut *st,
                                State::Idle { next_gen: gen_id, prev_worker: None },
                            );
                            match prev {
                                State::Starting { gen_id: g, stop_flag, cmd_tx, done_rx, worker, .. }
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

async fn wait_worker_done(rx: &mut tokio::sync::watch::Receiver<bool>) -> bool {
    loop {
        if *rx.borrow_and_update() {
            return true;
        }
        if rx.changed().await.is_err() {
            return *rx.borrow();
        }
    }
}

fn fail_starting_or_rollback_locked(st: &mut State, gen_id: u64, dir: Option<PathBuf>, error: String) {
    fail_starting_or_rollback_parts_locked(st, gen_id, dir, error, String::new());
}

fn fail_starting_or_rollback_parts_locked(
    st: &mut State,
    gen_id: u64,
    dir: Option<PathBuf>,
    primary_head: String,
    latest_tail: String,
) {
    match st {
        State::Starting { gen_id: g, .. } if *g == gen_id => {
            let prev = std::mem::replace(st, State::Idle { next_gen: gen_id, prev_worker: None });
            if let State::Starting {
                launch_deadline,
                stop_flag,
                mut cmd_tx,
                mut unspawned_done_tx,
                done_rx,
                worker,
                ..
            } = prev
            {
                stop_flag.store(true, Ordering::Release);
                if let Some(tx) = cmd_tx.take() {
                    let _ = tx.send(WorkerCmd::Fail);
                }
                let formatted = format_sticky_error_parts(&primary_head, None, None, &latest_tail, false);
                if worker.is_none() {
                    if let Some(done_tx) = unspawned_done_tx.take() {
                        let _ = done_tx.send(true);
                        *st = State::Failed {
                            dir,
                            error: formatted,
                            cleanup_error: None,
                            done_rx: Some(done_rx),
                            worker,
                        };
                        return;
                    }
                }
                if *done_rx.borrow() || (worker.is_none() && done_rx.has_changed().is_err()) {
                    *st = State::Failed {
                        dir,
                        error: formatted,
                        cleanup_error: None,
                        done_rx: Some(done_rx),
                        worker,
                    };
                } else {
                    *st = State::Stopping {
                        gen_id,
                        wait_deadline: Some(launch_deadline),
                        reason: StopReason::StickyFailure { dir, primary_head, latest_tail },
                        done_rx,
                        worker,
                    };
                }
            }
        }
        State::Running { gen_id: g, .. } if *g == gen_id => {
            let prev = std::mem::replace(st, State::Idle { next_gen: gen_id, prev_worker: None });
            if let State::Running { session, stop_flag, mut cmd_tx, done_rx, worker, .. } = prev {
                session.alive_flag.store(false, Ordering::SeqCst);
                stop_flag.store(true, Ordering::Release);
                if let Some(tx) = cmd_tx.take() {
                    let _ = tx.send(WorkerCmd::Fail);
                }
                let eff_dir = dir.or_else(|| Some(session.dir.clone()));
                *st = State::Stopping {
                    gen_id,
                    wait_deadline: None,
                    reason: StopReason::StickyFailure { dir: eff_dir, primary_head, latest_tail },
                    done_rx,
                    worker,
                };
            }
        }
        State::Stopping { gen_id: g, reason: reason @ StopReason::RollbackToIdle, .. } if *g == gen_id => {
            *reason = StopReason::StickyFailure { dir, primary_head, latest_tail };
        }
        _ => {}
    }
}

fn record_worker_primary_failure(
    weak_inner: &Weak<LazyPrivateInner>,
    gen_id: u64,
    dir: Option<PathBuf>,
    primary_head: String,
) {
    record_worker_primary_failure_parts(weak_inner, gen_id, dir, primary_head, String::new());
}

fn record_worker_primary_failure_parts(
    weak_inner: &Weak<LazyPrivateInner>,
    gen_id: u64,
    dir: Option<PathBuf>,
    primary_head: String,
    latest_tail: String,
) {
    if let Some(inner) = weak_inner.upgrade() {
        if inner.closing.load(Ordering::Acquire) {
            return;
        }
        let mut st = inner.state.lock().unwrap();
        fail_starting_or_rollback_parts_locked(&mut st, gen_id, dir, primary_head, latest_tail);
    }
}

fn is_generic_exit_placeholder(msg: &str) -> bool {
    matches!(
        msg,
        "" | "private desktop stopped"
            | "private desktop exited unexpectedly"
            | "private desktop exited during request"
    )
}

fn truncate_utf8_prefix(mut s: String, cap: usize) -> String {
    if s.len() > cap {
        let mut end = cap;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

/// Format primary cause, exit status note, cleanup cause (all without stderr tails), and ONE
/// copy of the newest bounded `latest_tail` (`""` or `" (...)"`) so stderr tails are never
/// duplicated or truncated behind older stderr snapshots.
fn format_sticky_error_parts(
    primary_head: &str,
    status_head: Option<&str>,
    cleanup_head: Option<&str>,
    latest_tail: &str,
    reconnect_suffix: bool,
) -> String {
    let mut head = match status_head {
        Some(sh) if !sh.is_empty() && is_generic_exit_placeholder(primary_head) => sh.to_owned(),
        _ if !primary_head.is_empty() => primary_head.to_owned(),
        Some(sh) if !sh.is_empty() => sh.to_owned(),
        _ => "private desktop stopped".to_owned(),
    };
    if let Some(sh) = status_head {
        if !sh.is_empty() && !is_generic_exit_placeholder(sh) && !head.contains(sh) {
            head = format!("{head}; {sh}");
        }
    }
    if let Some(ch) = cleanup_head {
        if !ch.is_empty() && !head.contains(ch) {
            head = format!("{head}; cleanup failed: {ch}");
        }
    }
    let mut out = truncate_utf8_prefix(head, 768);
    if !latest_tail.is_empty() {
        if latest_tail.starts_with(" (") {
            out.push_str(latest_tail);
        } else {
            out.push_str(" (");
            out.push_str(latest_tail);
            out.push(')');
        }
    }
    if reconnect_suffix && !out.contains("reconnect MCP") {
        out.push_str("; reconnect MCP to start a new session");
    }
    out
}

fn finish_worker_state(
    weak_inner: &Weak<LazyPrivateInner>,
    gen_id: u64,
    detail: Option<WorkerFailDetail>,
    reap_head: Option<String>,
    detach_worker_for_fallback: bool,
    allow_idle_restore: bool,
    done_tx: &tokio::sync::watch::Sender<bool>,
) {
    if let Some(inner) = weak_inner.upgrade() {
        let closing = inner.closing.load(Ordering::Acquire);
        let mut st = inner.state.lock().unwrap();
        let prev = std::mem::replace(&mut *st, State::Idle { next_gen: gen_id, prev_worker: None });
        let latest_tail_ref = detail.as_ref().map(|d| d.latest_tail.as_str()).unwrap_or("");
        let cleanup_err = reap_head.as_ref().map(|ch| {
            if latest_tail_ref.is_empty() {
                ch.clone()
            } else if latest_tail_ref.starts_with(" (") {
                format!("{ch}{latest_tail_ref}")
            } else {
                format!("{ch} ({latest_tail_ref})")
            }
        });
        *st = match prev {
            State::Stopping { gen_id: g, reason, done_rx, mut worker, .. } if g == gen_id => {
                if detach_worker_for_fallback {
                    let _ = worker.take();
                }
                match reason {
                    StopReason::Closing => {
                        State::Closed { cleanup_error: cleanup_err, done_rx: Some(done_rx), worker }
                    }
                    StopReason::RollbackToIdle => {
                        let has_actual_failure =
                            detail.as_ref().is_some_and(|d| d.status_head.is_some()) || cleanup_err.is_some();
                        if closing {
                            State::Closed { cleanup_error: cleanup_err, done_rx: Some(done_rx), worker }
                        } else if has_actual_failure {
                            let status_h = detail.as_ref().and_then(|d| d.status_head.as_deref());
                            let tail_s = detail.as_ref().map_or("", |d| d.latest_tail.as_str());
                            let reconn = detail.as_ref().is_some_and(|d| d.reconnect_suffix);
                            let full_err =
                                format_sticky_error_parts("", status_h, reap_head.as_deref(), tail_s, reconn);
                            State::Failed {
                                dir: detail.and_then(|d| d.dir),
                                error: full_err,
                                cleanup_error: cleanup_err,
                                done_rx: Some(done_rx),
                                worker,
                            }
                        } else if allow_idle_restore {
                            State::Idle { next_gen: gen_id, prev_worker: worker }
                        } else {
                            State::Failed {
                                dir: detail.and_then(|d| d.dir),
                                error: "lazy private desktop startup did not complete cleanly".into(),
                                cleanup_error: None,
                                done_rx: Some(done_rx),
                                worker,
                            }
                        }
                    }
                    StopReason::StickyFailure { dir, primary_head, latest_tail } => {
                        let eff_dir = dir.or_else(|| detail.as_ref().and_then(|d| d.dir.clone()));
                        let status_h = detail.as_ref().and_then(|d| d.status_head.as_deref());
                        let eff_tail = match detail.as_ref() {
                            Some(d) if !d.latest_tail.is_empty() => d.latest_tail.as_str(),
                            _ => latest_tail.as_str(),
                        };
                        let reconn = detail.as_ref().is_some_and(|d| d.reconnect_suffix);
                        let full_err = format_sticky_error_parts(
                            &primary_head,
                            status_h,
                            reap_head.as_deref(),
                            eff_tail,
                            reconn,
                        );
                        if closing {
                            State::Closed { cleanup_error: cleanup_err, done_rx: Some(done_rx), worker }
                        } else {
                            State::Failed {
                                dir: eff_dir,
                                error: full_err,
                                cleanup_error: cleanup_err,
                                done_rx: Some(done_rx),
                                worker,
                            }
                        }
                    }
                }
            }
            State::Starting { gen_id: g, done_rx, mut worker, .. }
            | State::Running { gen_id: g, done_rx, mut worker, .. }
                if g == gen_id =>
            {
                if detach_worker_for_fallback {
                    let _ = worker.take();
                }
                if closing {
                    State::Closed { cleanup_error: cleanup_err, done_rx: Some(done_rx), worker }
                } else {
                    let eff_dir = detail.as_ref().and_then(|d| d.dir.clone());
                    let status_h = detail
                        .as_ref()
                        .and_then(|d| d.status_head.as_deref())
                        .or(Some("private desktop exited unexpectedly"));
                    let reconn = detail.as_ref().is_some_and(|d| d.reconnect_suffix);
                    let full_err = format_sticky_error_parts(
                        "",
                        status_h,
                        reap_head.as_deref(),
                        latest_tail_ref,
                        reconn,
                    );
                    State::Failed {
                        dir: eff_dir,
                        error: full_err,
                        cleanup_error: cleanup_err,
                        done_rx: Some(done_rx),
                        worker,
                    }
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
    launch_deadline: Instant,
    cfg: LazyPrivateConfig,
    stop_flag: Arc<AtomicBool>,
    cmd_rx: std::sync::mpsc::Receiver<WorkerCmd>,
    cand_tx: tokio::sync::oneshot::Sender<std::result::Result<CommittedSession, StartFailure>>,
    done_tx: Arc<tokio::sync::watch::Sender<bool>>,
) {
    let mut finalizer = WorkerFinalizerGuard::new(weak_inner.clone(), gen_id, done_tx);
    let should_stop = || stop_flag.load(Ordering::Acquire);
    let check_deadline = || -> Result<()> {
        ensure!(Instant::now() < launch_deadline, "timed out starting lazy private desktop");
        Ok(())
    };

    if should_stop() {
        finalizer.complete(None, None, false, true);
        return;
    }

    let check_live_or_deadline = || -> Result<()> {
        if should_stop() {
            return Err(kmscua::RequestCancelled.into());
        }
        check_deadline()
    };
    let preflight = (|| -> Result<(ValidatedHelperDir, PathBuf, String, u32)> {
        check_live_or_deadline()?;
        let uid = std::fs::metadata("/proc/self").context("inspect /proc/self")?.uid();
        let raw_exe = std::env::current_exe().context("locate cua executable")?;
        let canonical_exe =
            std::fs::canonicalize(&raw_exe).with_context(|| format!("canonicalize {}", raw_exe.display()))?;
        check_live_or_deadline()?;
        let ov_env = match &cfg.libdir_override {
            Some(ov) => Some(ov.clone()),
            None => std::env::var_os("KMSCUA_PRIVATE_LIBDIR"),
        };
        let helper = resolve_helper_dir_cancellable(
            ov_env.as_deref(),
            &canonical_exe,
            uid,
            cfg.tablet,
            &check_live_or_deadline,
        )?;
        check_live_or_deadline()?;
        let python = resolve_trusted_python(uid)?;
        let controlled_path = build_controlled_path(uid)?;
        check_live_or_deadline()?;
        Ok((helper, python, controlled_path, uid))
    })();

    let (helper, python, controlled_path, uid) = match preflight {
        Ok(v) => v,
        Err(e) => {
            if e.downcast_ref::<kmscua::RequestCancelled>().is_some() && should_stop() {
                finalizer.complete(None, None, false, true);
                return;
            }
            let msg = format!("{e:#}");
            record_worker_primary_failure(&weak_inner, gen_id, None, msg.clone());
            let _ = cand_tx.send(Err(StartFailure { error: msg.clone() }));
            finalizer.complete(
                Some(WorkerFailDetail {
                    dir: None,
                    status_head: Some(msg),
                    latest_tail: String::new(),
                    reconnect_suffix: false,
                }),
                None,
                false,
                false,
            );
            return;
        }
    };

    if should_stop() {
        finalizer.complete(None, None, false, true);
        return;
    }
    if let Err(e) = check_deadline() {
        let msg = format!("{e:#}");
        record_worker_primary_failure(&weak_inner, gen_id, None, msg.clone());
        let _ = cand_tx.send(Err(StartFailure { error: msg.clone() }));
        finalizer.complete(
            Some(WorkerFailDetail {
                dir: None,
                status_head: Some(msg),
                latest_tail: String::new(),
                reconnect_suffix: false,
            }),
            None,
            false,
            false,
        );
        return;
    }

    let pair_res = UnixStream::pair().context("create private readiness socketpair");
    let (mut ready_parent, ready_child) = match pair_res {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("{e:#}");
            record_worker_primary_failure(&weak_inner, gen_id, None, msg.clone());
            let _ = cand_tx.send(Err(StartFailure { error: msg.clone() }));
            finalizer.complete(
                Some(WorkerFailDetail {
                    dir: None,
                    status_head: Some(msg),
                    latest_tail: String::new(),
                    reconnect_suffix: false,
                }),
                None,
                false,
                false,
            );
            return;
        }
    };

    let mut cmd = Command::new(&python);
    cmd.args(["-I", "-B"]).arg(&helper.start_path).args([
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
    cmd.env("PATH", controlled_path);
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
    if let Some(bus) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").and_then(|v| v.into_string().ok()) {
        if !bus.is_empty() && !bus.chars().any(|c| c.is_control()) {
            cmd.env("DBUS_SESSION_BUS_ADDRESS", bus);
        }
    }

    cmd.current_dir("/")
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(OwnedFd::from(ready_child)))
        .stderr(Stdio::piped());

    if should_stop() {
        finalizer.complete(None, None, false, true);
        return;
    }
    if let Err(e) = check_deadline() {
        let msg = format!("{e:#}");
        record_worker_primary_failure(&weak_inner, gen_id, None, msg.clone());
        let _ = cand_tx.send(Err(StartFailure { error: msg.clone() }));
        finalizer.complete(
            Some(WorkerFailDetail {
                dir: None,
                status_head: Some(msg),
                latest_tail: String::new(),
                reconnect_suffix: false,
            }),
            None,
            false,
            false,
        );
        return;
    }

    // Ensure the background reaper thread is running BEFORE `cmd.spawn()` so no `Child` can ever
    // be spawned without a guaranteed-live reaper channel!
    let reaper_tx = match ensure_reaper_sender(&weak_inner) {
        Ok(tx) => tx,
        Err(e) => {
            let msg = format!("spawn background reaper thread failed: {e}");
            record_worker_primary_failure(&weak_inner, gen_id, None, msg.clone());
            let _ = cand_tx.send(Err(StartFailure { error: msg.clone() }));
            finalizer.complete(
                Some(WorkerFailDetail {
                    dir: None,
                    status_head: Some(msg),
                    latest_tail: String::new(),
                    reconnect_suffix: false,
                }),
                None,
                false,
                false,
            );
            return;
        }
    };

    #[cfg(test)]
    {
        if let Some(inner_hook) = weak_inner.upgrade() {
            let hook = inner_hook.post_reaper_pre_child_spawn_hook.lock().unwrap().take();
            if let Some(f) = hook {
                f();
            }
        }
    }

    // Re-check stop and absolute deadline immediately after reaper startup before spawning Python!
    if should_stop() {
        finalizer.complete(None, None, false, true);
        return;
    }
    if let Err(e) = check_deadline() {
        let msg = format!("{e:#}");
        record_worker_primary_failure(&weak_inner, gen_id, None, msg.clone());
        let _ = cand_tx.send(Err(StartFailure { error: msg.clone() }));
        finalizer.complete(
            Some(WorkerFailDetail {
                dir: None,
                status_head: Some(msg),
                latest_tail: String::new(),
                reconnect_suffix: false,
            }),
            None,
            false,
            false,
        );
        return;
    }

    let spawn_result = cmd.spawn().with_context(|| format!("spawn {}", helper.start_path.display()));
    // Drop `cmd` immediately so its `Stdio::from(ready_child)` FD closes in the parent process!
    drop(cmd);
    let mut child = match spawn_result {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("{e:#}");
            record_worker_primary_failure(&weak_inner, gen_id, None, msg.clone());
            let _ = cand_tx.send(Err(StartFailure { error: msg.clone() }));
            finalizer.complete(
                Some(WorkerFailDetail {
                    dir: None,
                    status_head: Some(msg),
                    latest_tail: String::new(),
                    reconnect_suffix: false,
                }),
                None,
                false,
                false,
            );
            return;
        }
    };

    let err_pipe_opt = child.stderr.take();
    // Install `OwnedChildGuard` immediately after spawn before any fallible thread creation!
    let mut child_guard = OwnedChildGuard::new(child, cfg.shutdown_budget, Some(reaper_tx));
    let mut collector = match err_pipe_opt {
        Some(err_pipe) => match StderrCollector::spawn(err_pipe) {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("spawn stderr collector thread failed: {e}");
                record_worker_primary_failure(&weak_inner, gen_id, None, msg.clone());
                let _ = cand_tx.send(Err(StartFailure { error: msg.clone() }));
                let out =
                    cleanup_owned_child(child_guard, StderrCollector::empty(), "failed lazy desktop cleanup");
                finalizer.complete(
                    Some(WorkerFailDetail {
                        dir: None,
                        status_head: Some(msg),
                        latest_tail: out.latest_tail,
                        reconnect_suffix: false,
                    }),
                    out.cleanup_head,
                    out.deferred_fallback.is_some(),
                    false,
                );
                if let Some(job) = out.deferred_fallback {
                    wait_cooperative_fallback(job);
                }
                return;
            }
        },
        None => StderrCollector::empty(),
    };

    if should_stop() {
        let out = cleanup_owned_child(child_guard, collector, "cancelled lazy desktop cleanup");
        let clean_cancel = out.cleanup_head.is_none();
        finalizer.complete(
            (!out.latest_tail.is_empty()).then(|| WorkerFailDetail {
                dir: None,
                status_head: None,
                latest_tail: out.latest_tail,
                reconnect_suffix: false,
            }),
            out.cleanup_head,
            out.deferred_fallback.is_some(),
            clean_cancel,
        );
        if let Some(job) = out.deferred_fallback {
            wait_cooperative_fallback(job);
        }
        return;
    }

    // Read READY JSON line while monitoring child liveness, launch deadline, and stop_flag.
    let cancelled_at_checkpoint = AtomicBool::new(false);
    let exited_before_cleanup = AtomicBool::new(false);
    let raw_ready_res = {
        let child_cell = Mutex::new(child_guard.child_mut());
        read_bounded_ready_line(&mut ready_parent, MAX_READY_BYTES, launch_deadline, &|| {
            if should_stop() {
                cancelled_at_checkpoint.store(true, Ordering::Release);
                return Err(kmscua::RequestCancelled.into());
            }
            let mut c = child_cell.lock().unwrap();
            if let Some(status) = try_wait_retrying(&mut c).context("poll private desktop launcher")? {
                exited_before_cleanup.store(true, Ordering::Release);
                bail!("private desktop launcher exited ({status}) before readiness");
            }
            Ok(())
        })
    };
    let zero_byte_ready_eof =
        raw_ready_res.as_ref().err().is_some_and(|e| e.downcast_ref::<EmptyReadinessEof>().is_some());
    drop(ready_parent);

    // If the launcher closed `ready_fd` with zero bytes (standard startup preflight failure where
    // `finally:` closes FD 1 right before `sys.exit(1)`), observe its own exit status while `stdin`
    // is STILL OPEN so we positively distinguish a startup exit from a cleanup exit!
    if zero_byte_ready_eof && !exited_before_cleanup.load(Ordering::Acquire) {
        let settle_until = Instant::now() + Duration::from_millis(80);
        while Instant::now() < settle_until {
            if let Ok(Some(_)) = try_wait_retrying(child_guard.child_mut()) {
                exited_before_cleanup.store(true, Ordering::Release);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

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
            cancelled_at_checkpoint.store(true, Ordering::Release);
            return Err(kmscua::RequestCancelled.into());
        }
        if let Some(status) =
            try_wait_retrying(child_guard.child_mut()).context("poll private desktop launcher")?
        {
            exited_before_cleanup.store(true, Ordering::Release);
            bail!("private desktop launcher exited ({status}) during attach");
        }
        let expected = ExpectedPrivateSession {
            dir_id: (rec.dir_dev, rec.dir_ino),
            control_id: (rec.control_dev, rec.control_ino),
            width: cfg.width,
            height: cfg.height,
            tablet: cfg.tablet,
        };
        let open_stop = || {
            if should_stop() {
                cancelled_at_checkpoint.store(true, Ordering::Release);
                true
            } else {
                false
            }
        };
        let desktop =
            PrivateDesktop::open_expected_until(&dir_path, Some(expected), launch_deadline, &open_stop)?;
        if should_stop() {
            cancelled_at_checkpoint.store(true, Ordering::Release);
            return Err(kmscua::RequestCancelled.into());
        }
        if let Some(status) =
            try_wait_retrying(child_guard.child_mut()).context("poll private desktop launcher")?
        {
            exited_before_cleanup.store(true, Ordering::Release);
            bail!("private desktop launcher exited ({status}) before commit");
        }
        check_deadline()?;
        Ok(CommittedSession {
            gen_id,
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
            let is_typed_cancel = err.downcast_ref::<kmscua::RequestCancelled>().is_some();
            let pure_cancel =
                cancelled_at_checkpoint.load(Ordering::Acquire) && should_stop() && is_typed_cancel;
            if pure_cancel {
                let out = cleanup_owned_child(child_guard, collector, "cancelled lazy desktop cleanup");
                let clean_cancel = out.cleanup_head.is_none();
                finalizer.complete(
                    (!out.latest_tail.is_empty()).then(|| WorkerFailDetail {
                        dir: None,
                        status_head: None,
                        latest_tail: out.latest_tail,
                        reconnect_suffix: false,
                    }),
                    out.cleanup_head,
                    out.deferred_fallback.is_some(),
                    clean_cancel,
                );
                if let Some(job) = out.deferred_fallback {
                    wait_cooperative_fallback(job);
                }
                return;
            }
            if !exited_before_cleanup.load(Ordering::Acquire) {
                if let Ok(Some(_)) = try_wait_retrying(child_guard.child_mut()) {
                    exited_before_cleanup.store(true, Ordering::Release);
                }
            }
            // Record pure `base_err` + `snap_tail` separately so `finish_worker_state` replaces
            // `snap_tail` with the newest `post_tail` once without truncation or duplication!
            let base_err = format!("{err:#}");
            let snap_tail = collector.format_tail();
            let early_msg = format_sticky_error_parts(&base_err, None, None, &snap_tail, false);
            record_worker_primary_failure_parts(
                &weak_inner,
                gen_id,
                announced_dir.clone(),
                base_err.clone(),
                snap_tail,
            );
            let _ = cand_tx.send(Err(StartFailure { error: early_msg }));

            let out = cleanup_owned_child(child_guard, collector, "failed lazy desktop cleanup");
            let cleanup_head = if announced_dir.is_none() && exited_before_cleanup.load(Ordering::Acquire) {
                None
            } else {
                out.cleanup_head
            };
            finalizer.complete(
                Some(WorkerFailDetail {
                    dir: announced_dir,
                    status_head: Some(base_err),
                    latest_tail: out.latest_tail,
                    reconnect_suffix: false,
                }),
                cleanup_head,
                out.deferred_fallback.is_some(),
                false,
            );
            if let Some(job) = out.deferred_fallback {
                wait_cooperative_fallback(job);
            }
            return;
        }
    };

    let alive_flag = session.alive_flag.clone();
    let exit_reason = session.exit_reason.clone();
    let committed_dir = session.dir.clone();

    if cand_tx.send(Ok(session)).is_err() {
        let out = cleanup_owned_child(child_guard, collector, "cancelled lazy desktop cleanup");
        let clean_cancel = out.cleanup_head.is_none();
        finalizer.complete(
            (!out.latest_tail.is_empty()).then(|| WorkerFailDetail {
                dir: None,
                status_head: None,
                latest_tail: out.latest_tail,
                reconnect_suffix: false,
            }),
            out.cleanup_head,
            out.deferred_fallback.is_some(),
            clean_cancel,
        );
        if let Some(job) = out.deferred_fallback {
            wait_cooperative_fallback(job);
        }
        return;
    }

    // Wait for CommitAck vs Rollback/Fail/Shutdown before entering Running loop.
    loop {
        if should_stop() {
            let out = cleanup_owned_child(child_guard, collector, "cancelled lazy desktop cleanup");
            let clean_cancel = out.cleanup_head.is_none();
            finalizer.complete(
                (!out.latest_tail.is_empty()).then(|| WorkerFailDetail {
                    dir: Some(committed_dir),
                    status_head: None,
                    latest_tail: out.latest_tail,
                    reconnect_suffix: false,
                }),
                out.cleanup_head,
                out.deferred_fallback.is_some(),
                clean_cancel,
            );
            if let Some(job) = out.deferred_fallback {
                wait_cooperative_fallback(job);
            }
            return;
        }
        match try_wait_retrying(child_guard.child_mut()) {
            Ok(Some(status)) => {
                // R4 Blocker #4: Mark generation dead (`alive_flag = false`) and publish
                // provisional exit status IMMEDIATELY BEFORE draining stderr so no concurrent
                // pre-commit pin check can commit a reaped launcher while `control.sock` lingers!
                let _ = child_guard.child.take();
                drop(child_guard.stdin_writer.take());
                let status_head = format!("private desktop exited unexpectedly ({status}) before commit");
                // Publish death + bare status BEFORE taking the stderr collector ring mutex!
                alive_flag.store(false, Ordering::SeqCst);
                *exit_reason.lock().unwrap() = Some(status_head.clone());
                record_worker_primary_failure_parts(
                    &weak_inner,
                    gen_id,
                    Some(committed_dir.clone()),
                    status_head.clone(),
                    String::new(),
                );
                let snap_tail = collector.format_tail();
                if !snap_tail.is_empty() {
                    let prov_msg = format_sticky_error_parts(&status_head, None, None, &snap_tail, false);
                    *exit_reason.lock().unwrap() = Some(prov_msg);
                    record_worker_primary_failure_parts(
                        &weak_inner,
                        gen_id,
                        Some(committed_dir.clone()),
                        status_head.clone(),
                        snap_tail,
                    );
                }
                #[cfg(test)]
                {
                    if let Some(inner_b) = weak_inner.upgrade() {
                        let b = inner_b.stderr_drain_barrier.lock().unwrap().take();
                        if let Some(bar) = b {
                            bar.wait();
                        }
                    }
                }
                collector.drain_and_join_bounded(Duration::from_millis(60));
                let latest_tail = collector.format_tail();
                let final_msg = format_sticky_error_parts(&status_head, None, None, &latest_tail, false);
                *exit_reason.lock().unwrap() = Some(final_msg);
                finalizer.complete(
                    Some(WorkerFailDetail {
                        dir: Some(committed_dir),
                        status_head: Some(status_head),
                        latest_tail,
                        reconnect_suffix: false,
                    }),
                    None,
                    false,
                    false,
                );
                return;
            }
            Ok(None) => {}
            Err(e) => {
                let status_head = format!("poll private desktop failed: {e}");
                *exit_reason.lock().unwrap() = Some(status_head.clone());
                alive_flag.store(false, Ordering::SeqCst);
                record_worker_primary_failure(
                    &weak_inner,
                    gen_id,
                    Some(committed_dir.clone()),
                    status_head.clone(),
                );
                let out = cleanup_owned_child(child_guard, collector, "private desktop shutdown");
                finalizer.complete(
                    Some(WorkerFailDetail {
                        dir: Some(committed_dir),
                        status_head: Some(status_head),
                        latest_tail: out.latest_tail,
                        reconnect_suffix: false,
                    }),
                    out.cleanup_head,
                    out.deferred_fallback.is_some(),
                    false,
                );
                if let Some(job) = out.deferred_fallback {
                    wait_cooperative_fallback(job);
                }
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
            alive_flag.store(false, Ordering::SeqCst);
            let out = cleanup_owned_child(child_guard, collector, "private desktop shutdown");
            let detail_opt = (!out.latest_tail.is_empty()).then(|| WorkerFailDetail {
                dir: Some(committed_dir),
                status_head: None,
                latest_tail: out.latest_tail,
                reconnect_suffix: false,
            });
            finalizer.complete(detail_opt, out.cleanup_head, out.deferred_fallback.is_some(), false);
            if let Some(job) = out.deferred_fallback {
                wait_cooperative_fallback(job);
            }
            return;
        }

        match try_wait_retrying(child_guard.child_mut()) {
            Ok(Some(status)) => {
                // R4 Blocker #4: Mark generation dead (`alive_flag = false`) and retire the
                // `Running` state with provisional exit status IMMEDIATELY BEFORE draining stderr
                // so no concurrent tool call can publish a stale screenshot during the drain!
                let _ = child_guard.child.take();
                drop(child_guard.stdin_writer.take());
                let status_head = format!("private desktop exited unexpectedly ({status})");
                // Publish death + bare status BEFORE taking the stderr collector ring mutex!
                alive_flag.store(false, Ordering::SeqCst);
                let bare_msg = format_sticky_error_parts(&status_head, None, None, "", true);
                *exit_reason.lock().unwrap() = Some(bare_msg);
                record_worker_primary_failure_parts(
                    &weak_inner,
                    gen_id,
                    Some(committed_dir.clone()),
                    status_head.clone(),
                    String::new(),
                );
                let snap_tail = collector.format_tail();
                if !snap_tail.is_empty() {
                    let prov_msg = format_sticky_error_parts(&status_head, None, None, &snap_tail, true);
                    *exit_reason.lock().unwrap() = Some(prov_msg);
                    record_worker_primary_failure_parts(
                        &weak_inner,
                        gen_id,
                        Some(committed_dir.clone()),
                        status_head.clone(),
                        snap_tail,
                    );
                }
                #[cfg(test)]
                {
                    if let Some(inner_b) = weak_inner.upgrade() {
                        let b = inner_b.stderr_drain_barrier.lock().unwrap().take();
                        if let Some(bar) = b {
                            bar.wait();
                        }
                    }
                }
                collector.drain_and_join_bounded(Duration::from_millis(60));
                let latest_tail = collector.format_tail();
                let final_msg = format_sticky_error_parts(&status_head, None, None, &latest_tail, true);
                *exit_reason.lock().unwrap() = Some(final_msg);
                finalizer.complete(
                    Some(WorkerFailDetail {
                        dir: Some(committed_dir),
                        status_head: Some(status_head),
                        latest_tail,
                        reconnect_suffix: true,
                    }),
                    None,
                    false,
                    false,
                );
                return;
            }
            Ok(None) => {}
            Err(e) => {
                let status_head = format!("poll running private desktop failed: {e}");
                *exit_reason.lock().unwrap() = Some(status_head.clone());
                alive_flag.store(false, Ordering::SeqCst);
                record_worker_primary_failure(
                    &weak_inner,
                    gen_id,
                    Some(committed_dir.clone()),
                    status_head.clone(),
                );
                let out = cleanup_owned_child(child_guard, collector, "private desktop shutdown");
                finalizer.complete(
                    Some(WorkerFailDetail {
                        dir: Some(committed_dir),
                        status_head: Some(status_head),
                        latest_tail: out.latest_tail,
                        reconnect_suffix: true,
                    }),
                    out.cleanup_head,
                    out.deferred_fallback.is_some(),
                    false,
                );
                if let Some(job) = out.deferred_fallback {
                    wait_cooperative_fallback(job);
                }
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

    fn interrupt_active(&self) {
        self.begin_shutdown();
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
                State::Failed { dir, error, .. } => Snapshot::Failed(dir.clone(), error.clone()),
                State::Stopping {
                    reason: StopReason::StickyFailure { dir, primary_head, latest_tail },
                    ..
                } => Snapshot::Failed(
                    dir.clone(),
                    format_sticky_error_parts(primary_head, None, None, latest_tail, false),
                ),
                State::Closed { .. } | State::Stopping { reason: StopReason::Closing, .. } => {
                    Snapshot::Failed(None, "private desktop session is closed".into())
                }
                State::Idle { .. }
                | State::JoiningPrev { .. }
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
                match session.desktop.check_live_pin_status() {
                    kmscua_desktop::backend::PrivatePinStatus::Matching(_) => {}
                    kmscua_desktop::backend::PrivatePinStatus::Replaced => {
                        let reason = "private session replaced".to_owned();
                        self.retire_failed(reason.clone());
                        return self.format_failed_doctor(Some(&session.dir), &reason, buttons);
                    }
                    kmscua_desktop::backend::PrivatePinStatus::Missing => {
                        let reason = "private desktop control socket disappeared".to_owned();
                        self.retire_failed(reason.clone());
                        return self.format_failed_doctor(Some(&session.dir), &reason, buttons);
                    }
                    kmscua_desktop::backend::PrivatePinStatus::Indeterminate(detail) => {
                        let msg = format!("cannot verify private desktop socket pin: {detail}");
                        return self.format_failed_doctor(Some(&session.dir), &msg, buttons);
                    }
                }
                let base_str = session.desktop.doctor(buttons.clone());
                // Re-check terminal session loss (child exit or missing/replaced pin) after the
                // diagnostic query; a transient `focus` failure or indeterminate metadata error on
                // a still-live pinned desktop returns diagnostic JSON (without `run_argv_prefix`)
                // WITHOUT tearing down the healthy session!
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
                match session.desktop.check_live_pin_status() {
                    kmscua_desktop::backend::PrivatePinStatus::Matching(_) => {}
                    kmscua_desktop::backend::PrivatePinStatus::Replaced => {
                        let reason = "private session replaced".to_owned();
                        self.retire_failed(reason.clone());
                        return self.format_failed_doctor(Some(&session.dir), &reason, buttons);
                    }
                    kmscua_desktop::backend::PrivatePinStatus::Missing => {
                        let reason = "private desktop control socket disappeared".to_owned();
                        self.retire_failed(reason.clone());
                        return self.format_failed_doctor(Some(&session.dir), &reason, buttons);
                    }
                    kmscua_desktop::backend::PrivatePinStatus::Indeterminate(detail) => {
                        let msg = format!("cannot verify private desktop socket pin: {detail}");
                        return self.format_failed_doctor(Some(&session.dir), &msg, buttons);
                    }
                }
                let Ok(mut val) = serde_json::from_str::<Value>(&base_str) else {
                    return self.format_failed_doctor(
                        Some(&session.dir),
                        "failed to encode private desktop doctor report",
                        buttons,
                    );
                };
                if val.get("daemon").is_none_or(Value::is_null) {
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("private_lazy".into(), Value::Bool(true));
                        obj.remove("control_path");
                        obj.remove("run_argv_prefix");
                    }
                    return serde_json::to_string_pretty(&val).unwrap_or(base_str);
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
        let controlled = build_controlled_path_with(uid, Some(&raw)).unwrap();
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
        assert!(
            err1.message.contains("decode private desktop readiness JSON"),
            "unexpected turn error: {}",
            err1.message
        );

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
        let ok = tokio::time::timeout(Duration::from_millis(100), wait_worker_done(&mut rx))
            .await
            .expect("wait_worker_done hung on dropped watch sender");
        assert!(!ok, "dropped watch sender without true must report false");

        // Also verify `finish_shutdown()` fails closed when `Stopping` has a closed `done_rx` and no handle!
        let cfg = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
        let backend = LazyPrivateBackend::new(cfg);
        {
            let (dtx, drx) = tokio::sync::watch::channel(false);
            drop(dtx);
            let mut st = backend.inner.state.lock().unwrap();
            *st = State::Stopping {
                gen_id: 1,
                wait_deadline: None,
                reason: StopReason::Closing,
                done_rx: drx,
                worker: None,
            };
        }
        let err = backend
            .finish_shutdown()
            .await
            .expect_err("Stopping with dropped done_tx and no worker handle must fail finish_shutdown!");
        assert!(err.to_string().contains("without finalizing shutdown"), "{err:#}");
    }

    #[test]
    fn validate_helper_dir_walks_directory_symlinks_with_cycle_guard_and_rejects_writable_children() {
        let uid = std::fs::metadata("/proc/self").unwrap().uid();
        let root = TempDir0700::new("dir-sym");
        let helper = root.path().join("helpers");
        populate_valid_helper_tree(&helper, false);
        let deps_lib = helper.join(".deps/usr/lib");
        std::fs::create_dir_all(&deps_lib).unwrap();
        std::fs::set_permissions(helper.join(".deps"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(helper.join(".deps/usr"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&deps_lib, std::fs::Permissions::from_mode(0o755)).unwrap();

        let ext_dir = root.path().join("ext-lib-target");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::set_permissions(&ext_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let nested_so = ext_dir.join("libnested.so");
        std::fs::write(&nested_so, b"ELF").unwrap();
        std::fs::set_permissions(&nested_so, std::fs::Permissions::from_mode(0o666)).unwrap();
        std::os::unix::fs::symlink(&ext_dir, deps_lib.join("subdir_link")).unwrap();
        // Also add a self-cycle symlink inside ext_dir to test visited_dirs cycle protection!
        std::os::unix::fs::symlink(&ext_dir, ext_dir.join("self_cycle")).unwrap();

        assert!(
            validate_helper_dir(&helper, uid, false).is_err(),
            "directory symlink hiding writable child must be rejected"
        );
        std::fs::set_permissions(&nested_so, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            validate_helper_dir(&helper, uid, false).is_ok(),
            "safe directory symlink with self-cycle should validate cleanly"
        );
    }

    #[tokio::test]
    async fn stderr_collector_bounds_surviving_writer_oversized_newline_free_and_invalid_utf8() {
        let root = TempDir0700::new("stderr-survive");
        let helpers = root.path().join("helpers");
        populate_valid_helper_tree(&helpers, false);
        let stop_writer_file = root.path().join("stop-surviving-writer");
        let child_started_file = root.path().join("child-writer-started");

        // Helper emits 40 KiB of newline-free + invalid UTF-8 bytes (`PARENT_DIAG`), spawns an
        // ACTIVELY WRITING detached grandchild blasting continuous chunks (`CHILD_ACTIVE_DIAG` +
        // `bytes([10])`), waits for a positive first-write handshake from the grandchild, and exits 1!
        std::fs::write(
            helpers.join("start"),
            format!(
                concat!(
                    "#!/usr/bin/env python3\n",
                    "import os, pathlib, subprocess, sys, time\n",
                    "buf = memoryview(b'A' * 40000 + b'\\xff\\xfePARENT_DIAG\\n')\n",
                    "while buf:\n",
                    "    buf = buf[os.write(2, buf):]\n",
                    "code = (\n",
                    "    'import os, pathlib, time\\n'\n",
                    "    'end = time.monotonic() + 4.0\\n'\n",
                    "    'stop_p = pathlib.Path({stop_f:?})\\n'\n",
                    "    'ready_p = pathlib.Path({ready_f:?})\\n'\n",
                    "    'chunk = (b\"CHILD_ACTIVE_DIAG\" + bytes([10])) * 256\\n'\n",
                    "    'os.write(2, chunk)\\n'\n",
                    "    'ready_p.write_text(\"1\")\\n'\n",
                    "    'while time.monotonic() < end and not stop_p.exists():\\n'\n",
                    "    '    try: os.write(2, chunk)\\n'\n",
                    "    '    except OSError: break\\n'\n",
                    ")\n",
                    "subprocess.Popen([sys.executable, '-c', code], ",
                    "stdin=subprocess.DEVNULL, stdout=2, stderr=2, start_new_session=True)\n",
                    "w_end = time.monotonic() + 2.0\n",
                    "while not pathlib.Path({ready_f:?}).is_file() and time.monotonic() < w_end:\n",
                    "    time.sleep(0.005)\n",
                    "assert pathlib.Path({ready_f:?}).is_file(), 'grandchild writer failed to start'\n",
                    "os.close(1)\n",
                    "sys.exit(1)\n",
                ),
                stop_f = stop_writer_file.display().to_string(),
                ready_f = child_started_file.display().to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(helpers.join("start"), std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
        cfg.libdir_override = Some(helpers.into_os_string());
        cfg.launch_timeout = Duration::from_secs(3);
        cfg.shutdown_budget = Duration::from_secs(2);
        let backend = LazyPrivateBackend::new(cfg);
        let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);

        let t0 = Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            backend.ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1))),
        )
        .await
        .expect("ensure_started hung on actively writing surviving stderr descendant")
        .err()
        .expect("expected startup error");
        assert!(
            t0.elapsed() < Duration::from_millis(900),
            "stderr drain blocked too long under active writer: {:?}",
            t0.elapsed()
        );
        assert!(child_started_file.is_file(), "active grandchild writer handshake missing");

        let wait_tail = Instant::now() + Duration::from_millis(350);
        let doc = loop {
            let d = backend.current_failed_doctor(None);
            if d.contains("CHILD_ACTIVE_DIAG") || Instant::now() >= wait_tail {
                break d;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(
            doc.contains("CHILD_ACTIVE_DIAG"),
            "grandchild-only marker missing from failed doctor: {doc} / {}",
            err.message
        );
        let dj: Value = serde_json::from_str(&doc).unwrap();
        let daemon_err = dj["daemon_error"].as_str().unwrap();
        assert!(
            daemon_err.len() <= MAX_STDERR_TAIL_BYTES + 1024,
            "retained stderr tail exceeded bound: {} bytes",
            daemon_err.len()
        );
        assert!(
            doc.len() <= 2 * MAX_STDERR_TAIL_BYTES + 2048,
            "doctor JSON exceeded bound: {} bytes",
            doc.len()
        );

        let t1 = Instant::now();
        tokio::time::timeout(Duration::from_secs(1), backend.finish_shutdown())
            .await
            .expect("finish_shutdown hung on actively writing surviving stderr descendant")
            .expect("prompt pre-READY exit 1 has no cleanup error");
        assert!(t1.elapsed() < Duration::from_millis(500), "finish_shutdown blocked: {:?}", t1.elapsed());

        let _ = std::fs::write(&stop_writer_file, "stop");
    }

    #[tokio::test]
    async fn cancellation_during_post_protocol_error_exit_delay_stays_sticky_failed() {
        // Blocker 4 + SF2 exact reproduction: helper emits malformed READY, stays alive waiting on
        // stdin EOF, and exits 3 in response to cleanup while turn cancels -> MUST stay sticky
        // Failed (no Idle retry), preserve primary protocol error, AND surface cleanup exit 3 on
        // `finish_shutdown()`!
        let root = TempDir0700::new("b4-race");
        let helpers = root.path().join("helpers");
        populate_valid_helper_tree(&helpers, false);
        let entered_delay = root.path().join("entered_delay");
        let release_exit = root.path().join("release_exit");
        let spawns_file = root.path().join("spawns.count");
        std::fs::write(
            helpers.join("start"),
            format!(
                concat!(
                    "#!/usr/bin/env python3\n",
                    "import os, pathlib, sys, time\n",
                    "open({spawns:?}, 'a').write('1\\n')\n",
                    "os.write(1, b'malformed-ready\\n')\n",
                    "os.close(1)\n",
                    "sys.stdin.read()\n",
                    "open({flag:?}, 'w').write('1')\n",
                    "end = time.monotonic() + 2.0\n",
                    "while not pathlib.Path({rel:?}).exists() and time.monotonic() < end:\n",
                    "    time.sleep(0.01)\n",
                    "sys.exit(3)\n",
                ),
                spawns = spawns_file.display().to_string(),
                flag = entered_delay.display().to_string(),
                rel = release_exit.display().to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(helpers.join("start"), std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
        cfg.libdir_override = Some(helpers.into_os_string());
        cfg.launch_timeout = Duration::from_secs(3);
        cfg.shutdown_budget = Duration::from_secs(2);
        let backend = Arc::new(LazyPrivateBackend::new(cfg));
        let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(tokio::sync::Notify::new());
        let b_clone = backend.clone();
        let cf_clone = cancel_flag.clone();
        let n_clone = notify.clone();
        let srx_clone = shut_rx.clone();
        let t = tokio::spawn(async move {
            b_clone
                .ensure_started(
                    "ping",
                    move || cf_clone.load(Ordering::Acquire),
                    async move { n_clone.notified().await },
                    &srx_clone,
                    |_| Ok((1, 1)),
                )
                .await
        });

        let wait_until = Instant::now() + Duration::from_secs(2);
        while !entered_delay.is_file() {
            assert!(Instant::now() < wait_until);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cancel_flag.store(true, Ordering::Release);
        notify.notify_waiters();
        std::fs::write(&release_exit, "1").unwrap();
        let _ = t.await.unwrap();

        // Wait for child to finish exiting 3, then verify next call sees sticky State::Failed
        // with ZERO second spawn!
        tokio::time::sleep(Duration::from_millis(150)).await;
        let retry_err = backend
            .ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1)))
            .await
            .err()
            .expect("retry after protocol+exit failure must stay sticky Failed");
        assert!(
            retry_err.message.contains("decode private desktop readiness JSON")
                && retry_err.message.contains("exited with"),
            "expected both protocol failure and non-zero exit status in sticky error: {}",
            retry_err.message
        );
        let spawn_count = std::fs::read_to_string(&spawns_file).unwrap().lines().count();
        assert_eq!(spawn_count, 1, "cancelled protocol failure falsely rolled back to Idle and respawned!");
        let shut_err = backend
            .finish_shutdown()
            .await
            .expect_err("still-alive helper exiting 3 on cleanup must surface from finish_shutdown!")
            .to_string();
        assert!(shut_err.contains("3"), "expected exit 3 in finish_shutdown error: {shut_err}");

        // Subcase B: Pure pre-READY cancellation where cleanup exits non-zero (exit 3) MUST NOT
        // restore Idle AND MUST surface the cleanup failure in `finish_shutdown()`!
        let helpers2 = root.path().join("helpers-cancel-nonzero");
        populate_valid_helper_tree(&helpers2, false);
        let ready_wait2 = root.path().join("waiting_cancel");
        std::fs::write(
            helpers2.join("start"),
            format!(
                concat!(
                    "#!/usr/bin/env python3\n",
                    "import sys\n",
                    "open({flag:?}, 'w').write('1')\n",
                    "sys.stdin.read()\n",
                    "sys.exit(3)\n",
                ),
                flag = ready_wait2.display().to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(helpers2.join("start"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg2 = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
        cfg2.libdir_override = Some(helpers2.into_os_string());
        let backend2 = Arc::new(LazyPrivateBackend::new(cfg2));
        let cf2 = Arc::new(AtomicBool::new(false));
        let n2 = Arc::new(tokio::sync::Notify::new());
        let b2 = backend2.clone();
        let cf2_c = cf2.clone();
        let n2_c = n2.clone();
        let srx2 = shut_rx.clone();
        let t2 = tokio::spawn(async move {
            b2.ensure_started(
                "ping",
                move || cf2_c.load(Ordering::Acquire),
                async move { n2_c.notified().await },
                &srx2,
                |_| Ok((1, 1)),
            )
            .await
        });
        let w2 = Instant::now() + Duration::from_secs(2);
        while !ready_wait2.is_file() {
            assert!(Instant::now() < w2);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cf2.store(true, Ordering::Release);
        n2.notify_waiters();
        let _ = t2.await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        let retry2 =
            backend2.ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1))).await;
        assert!(retry2.is_err(), "non-zero cleanup exit on cancel must become sticky Failed");
        assert!(
            backend2.finish_shutdown().await.is_err(),
            "non-zero cleanup exit 3 on cancel must surface in finish_shutdown"
        );
    }

    #[tokio::test]
    async fn retry_cancellation_during_prev_join_typed_connect_cancel_and_reaper_fallback() {
        // 1. R2 B4/B5: Cancel Turn 1 -> Turn 2 enters while previous worker join is still blocked,
        // then Turn 2 cancels/drops -> Turn 3 MUST succeed cleanly (never poisoned)!
        let root = TempDir0700::new("b4-join-retry");
        let helpers = root.path().join("helpers");
        populate_valid_helper_tree(&helpers, false);
        let state_dir = root.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let mode_file = state_dir.join("mode");
        std::fs::write(&mode_file, "hold_ready").unwrap();

        std::fs::write(
            helpers.join("start"),
            format!(
                concat!(
                    "#!/usr/bin/env python3\n",
                    "import json, os, pathlib, select, socket, sys, time\n",
                    "ST = pathlib.Path({st:?})\n",
                    "mode = (ST / 'mode').read_text().strip()\n",
                    "if mode == 'hold_ready':\n",
                    "    (ST / 'turn1_started').write_text('1')\n",
                    "    sys.stdin.read()\n",
                    "    sys.exit(0)\n",
                    "sys.stderr.write('private desktop: scope cua-test.scope verified (memory.max=536870912)\\n')\n",
                    "sys.stderr.flush()\n",
                    "sdir = ST / f's-{{os.getpid()}}'\n",
                    "os.mkdir(sdir, 0o700)\n",
                    "(ST / 'latest_sdir').write_text(str(sdir))\n",
                    "cs = socket.socket(socket.AF_UNIX)\n",
                    "cs.bind(str(sdir / 'control.sock'))\n",
                    "os.chmod(sdir / 'control.sock', 0o600)\n",
                    "if mode == 'full_backlog':\n",
                    "    cs.listen(1)\n",
                    "    fillers = []\n",
                    "    for _ in range(8):\n",
                    "        f = socket.socket(socket.AF_UNIX)\n",
                    "        f.setblocking(False)\n",
                    "        try:\n",
                    "            f.connect(str(sdir / 'control.sock'))\n",
                    "            fillers.append(f)\n",
                    "        except BlockingIOError:\n",
                    "            f.close()\n",
                    "            break\n",
                    "else:\n",
                    "    cs.listen(4)\n",
                    "sd_st = os.lstat(sdir)\n",
                    "cs_st = os.lstat(sdir / 'control.sock')\n",
                    "rec = json.dumps({{'v':1,'dir':str(sdir),'dir_dev':sd_st.st_dev,'dir_ino':sd_st.st_ino,",
                    "'control_dev':cs_st.st_dev,'control_ino':cs_st.st_ino,'width':640,'height':480,",
                    "'tablet':False,'xwayland':False}}, separators=(',',':')).encode() + b'\\n'\n",
                    "os.write(1, rec)\n",
                    "os.close(1)\n",
                    "if mode == 'full_backlog':\n",
                    "    (ST / 'backlog_ready').write_text('1')\n",
                    "    sys.stdin.read()\n",
                    "    cs.close()\n",
                    "    __import__('shutil').rmtree(sdir, ignore_errors=True)\n",
                    "    sys.exit(0)\n",
                    "cs.setblocking(False)\n",
                    "while True:\n",
                    "    r, _, _ = select.select([cs, 0], [], [], 0.05)\n",
                    "    if 0 in r and not os.read(0, 64):\n",
                    "        break\n",
                    "    if cs in r:\n",
                    "        cli, _ = cs.accept()\n",
                    "        req = json.loads(cli.recv(4096).decode())\n",
                    "        if req == ['info']:\n",
                    "            cli.sendall(b'+{{\"backend\":\"sway\",\"width\":640,\"height\":480}}\\n')\n",
                    "            cli.close()\n",
                    "            if mode == 'unlink_after_info':\n",
                    "                (sdir / 'control.sock').unlink(missing_ok=True)\n",
                    "        else:\n",
                    "            cli.close()\n",
                    "cs.close()\n",
                    "__import__('shutil').rmtree(sdir, ignore_errors=True)\n",
                ),
                st = state_dir.display().to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(helpers.join("start"), std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
        cfg.libdir_override = Some(helpers.into_os_string());
        cfg.launch_timeout = Duration::from_secs(4);
        cfg.shutdown_budget = Duration::from_secs(2);
        let backend = Arc::new(LazyPrivateBackend::new(cfg));
        let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);

        // Inject a slow `prev_worker` directly on `State::Idle` to deterministically hold Turn 2 inside `JoiningPrev`!
        let (unblock_join_tx, unblock_join_rx) = std::sync::mpsc::channel::<()>();
        let (entered_join_tx, entered_join_rx) = std::sync::mpsc::channel::<()>();
        let slow_prev = std::thread::spawn(move || {
            let _ = entered_join_tx.send(());
            let _ = unblock_join_rx.recv();
        });
        entered_join_rx.recv().unwrap();
        {
            let mut st = backend.inner.state.lock().unwrap();
            *st = State::Idle { next_gen: 1, prev_worker: Some(slow_prev) };
        }

        // Turn 2 starts, enters `JoiningPrev`, and is cancelled while `slow_prev` is still blocked!
        let cf_t2 = Arc::new(AtomicBool::new(false));
        let n_t2 = Arc::new(tokio::sync::Notify::new());
        let b_t2 = backend.clone();
        let cf_t2_c = cf_t2.clone();
        let n_t2_c = n_t2.clone();
        let srx_t2 = shut_rx.clone();
        let t2 = tokio::spawn(async move {
            b_t2.ensure_started(
                "ping",
                move || cf_t2_c.load(Ordering::Acquire),
                async move { n_t2_c.notified().await },
                &srx_t2,
                |_| Ok((1, 1)),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        cf_t2.store(true, Ordering::Release);
        n_t2.notify_waiters();
        let t2_err = t2.await.unwrap().err().expect("Turn 2 must cancel");
        assert_eq!(t2_err.message, "request cancelled");

        // Now release `slow_prev` and run Turn 3 with `full_backlog` to ALSO test typed
        // `RequestCancelled` through `connect_unix_cancellable` (.with_context wrapper)!
        std::fs::write(&mode_file, "full_backlog").unwrap();
        let _ = unblock_join_tx.send(());

        let cf_t3 = Arc::new(AtomicBool::new(false));
        let n_t3 = Arc::new(tokio::sync::Notify::new());
        let b_t3 = backend.clone();
        let cf_t3_c = cf_t3.clone();
        let n_t3_c = n_t3.clone();
        let srx_t3 = shut_rx.clone();
        let t3 = tokio::spawn(async move {
            b_t3.ensure_started(
                "ping",
                move || cf_t3_c.load(Ordering::Acquire),
                async move { n_t3_c.notified().await },
                &srx_t3,
                |_| Ok((1, 1)),
            )
            .await
        });
        let w_bl = Instant::now() + Duration::from_secs(2);
        while !state_dir.join("backlog_ready").is_file() {
            assert!(Instant::now() < w_bl);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Let `open_expected_until` enter `connect_unix_cancellable` EAGAIN retry loop, then cancel!
        tokio::time::sleep(Duration::from_millis(35)).await;
        cf_t3.store(true, Ordering::Release);
        n_t3.notify_waiters();
        let t3_err = t3.await.unwrap().err().expect("Turn 3 must cancel during connect retry");
        assert_eq!(t3_err.message, "request cancelled");

        // Turn 4 in normal mode MUST succeed (proving NEITHER `JoiningPrev` cancel NOR wrapped
        // connect-retry cancel poisoned the session into sticky Failed)!
        std::fs::write(&mode_file, "normal").unwrap();
        let ok_t4 = backend
            .ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1)))
            .await
            .expect("session was poisoned by previous retry/connect cancellation!");
        assert!(matches!(ok_t4, LazyAdmission::Ready));
        backend.finish_shutdown().await.unwrap();

        // 2. R3 Blocker 6: Both orderings around final `pin_task` observation + caller drop!
        // Ordering A: `pin_task` enters (`pre_pin_probe_barrier`), `control.sock` disappears,
        // `pin_task` observes Missing and records StickyFailure under `Starting`, hits
        // `post_pin_record_barrier`, caller future is aborted/dropped BEFORE polling `pin_task`,
        // then barrier releases -> failure MUST stay sticky (zero respawn)!
        {
            std::fs::write(&mode_file, "normal").unwrap();
            let mut cfg_pin_a =
                LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
            cfg_pin_a.libdir_override = Some(root.path().join("helpers").into_os_string());
            let backend_pin_a = Arc::new(LazyPrivateBackend::new(cfg_pin_a));
            let (pre_ent_tx, pre_ent_rx) = std::sync::mpsc::sync_channel(1);
            let (pre_res_tx, pre_res_rx) = std::sync::mpsc::sync_channel(1);
            *backend_pin_a.inner.pre_pin_probe_barrier.lock().unwrap() = Some(SyncStageBarrier {
                entered: Arc::new(pre_ent_tx),
                resume: Arc::new(Mutex::new(pre_res_rx)),
            });
            let (ent_tx, ent_rx) = std::sync::mpsc::sync_channel(1);
            let (res_tx, res_rx) = std::sync::mpsc::sync_channel(1);
            *backend_pin_a.inner.post_pin_record_barrier.lock().unwrap() =
                Some(SyncStageBarrier { entered: Arc::new(ent_tx), resume: Arc::new(Mutex::new(res_rx)) });
            let b_a = backend_pin_a.clone();
            let srx_a = shut_rx.clone();
            let caller_a = tokio::spawn(async move {
                b_a.ensure_started("ping", || false, std::future::pending(), &srx_a, |_| Ok((1, 1))).await
            });
            tokio::task::spawn_blocking(move || pre_ent_rx.recv_timeout(Duration::from_secs(3)).unwrap())
                .await
                .unwrap();
            let latest_sdir =
                PathBuf::from(std::fs::read_to_string(state_dir.join("latest_sdir")).unwrap().trim());
            std::fs::remove_file(latest_sdir.join("control.sock")).unwrap();
            let _ = pre_res_tx.send(());

            tokio::task::spawn_blocking(move || ent_rx.recv_timeout(Duration::from_secs(3)).unwrap())
                .await
                .unwrap();
            // Drop the caller future BEFORE it can poll `pin_task`!
            caller_a.abort();
            let _ = caller_a.await;
            let _ = res_tx.send(());

            let after_drop_err = backend_pin_a
                .ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1)))
                .await
                .err()
                .expect("dropped caller after pin failure falsely rolled back to Idle!");
            assert!(
                after_drop_err.message.contains("pin invalid")
                    || after_drop_err.message.contains("disappeared"),
                "{}",
                after_drop_err.message
            );
            backend_pin_a.finish_shutdown().await.unwrap();
        }

        // Ordering B (reverse): caller cancels & drops FIRST (entering `Stopping { RollbackToIdle }`)
        // while `pin_task` is paused at `pre_pin_probe_barrier`; when `pin_task` resumes and sees
        // `Missing` (because rollback tore down the helper), the earlier cancellation MUST win
        // and restore `State::Idle` cleanly!
        {
            std::fs::write(&mode_file, "normal").unwrap();
            let mut cfg_pin_b =
                LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
            cfg_pin_b.libdir_override = Some(root.path().join("helpers").into_os_string());
            let backend_pin_b = Arc::new(LazyPrivateBackend::new(cfg_pin_b));
            let (ent_tx, ent_rx) = std::sync::mpsc::sync_channel(1);
            let (res_tx, res_rx) = std::sync::mpsc::sync_channel(1);
            *backend_pin_b.inner.pre_pin_probe_barrier.lock().unwrap() =
                Some(SyncStageBarrier { entered: Arc::new(ent_tx), resume: Arc::new(Mutex::new(res_rx)) });
            let b_b = backend_pin_b.clone();
            let srx_b = shut_rx.clone();
            let caller_b = tokio::spawn(async move {
                b_b.ensure_started("ping", || false, std::future::pending(), &srx_b, |_| Ok((1, 1))).await
            });
            tokio::task::spawn_blocking(move || ent_rx.recv_timeout(Duration::from_secs(3)).unwrap())
                .await
                .unwrap();
            // Drop caller first so `PreCommitRollbackGuard` begins rollback teardown (which unlinks control.sock)!
            caller_b.abort();
            let _ = caller_b.await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = res_tx.send(());

            let ok_after_rev = backend_pin_b
                .ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1)))
                .await
                .expect("earlier cancellation before pin probe was poisoned by rollback socket unlink!");
            assert!(matches!(ok_after_rev, LazyAdmission::Ready));
            backend_pin_b.finish_shutdown().await.unwrap();
        }

        // 3. R3 SF1:
        // (a) `begin_shutdown()` firing after `State::Starting` reservation before worker spawn
        // finalizes cleanly (`finish_shutdown()` returns `Ok(())`);
        // (b) stop/deadline firing right after `ensure_reaper_sender` before `cmd.spawn()` never spawns Python!
        {
            let mut cfg_sf1 = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
            cfg_sf1.libdir_override = Some(root.path().join("helpers").into_os_string());
            let backend_sf1 = Arc::new(LazyPrivateBackend::new(cfg_sf1));
            let b_shut_hook = backend_sf1.clone();
            *backend_sf1.inner.pre_worker_spawn_hook.lock().unwrap() = Some(Box::new(move || {
                b_shut_hook.begin_shutdown();
            }));
            let res_sf1 = backend_sf1
                .ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1)))
                .await;
            assert!(res_sf1.is_err());
            backend_sf1
                .finish_shutdown()
                .await
                .expect("unspawned Starting reservation closed before worker spawn must finalize cleanly!");

            let pre_spawns = root.path().join("sf1b-spawns");
            let helpers_sf1b = root.path().join("helpers-sf1b");
            populate_valid_helper_tree(&helpers_sf1b, false);
            std::fs::write(
                helpers_sf1b.join("start"),
                format!(
                    "#!/usr/bin/env python3\nopen({:?}, 'a').write('1\\n')\n",
                    pre_spawns.display().to_string()
                ),
            )
            .unwrap();
            std::fs::set_permissions(helpers_sf1b.join("start"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            let mut cfg_sf1b =
                LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
            cfg_sf1b.libdir_override = Some(helpers_sf1b.into_os_string());
            let backend_sf1b = Arc::new(LazyPrivateBackend::new(cfg_sf1b));
            let b_stop_hook = backend_sf1b.clone();
            *backend_sf1b.inner.post_reaper_pre_child_spawn_hook.lock().unwrap() =
                Some(Box::new(move || {
                    b_stop_hook.begin_shutdown();
                }));
            let _ = backend_sf1b
                .ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1)))
                .await;
            backend_sf1b.finish_shutdown().await.unwrap();
            assert!(!pre_spawns.exists(), "Python spawned despite stop right after reaper creation!");
        }

        // 4. R3 SF2 + R4 SF5: Disconnected reaper publishes shutdown-budget timeout promptly
        // (`finish_shutdown()` returns `Err` without blocking on the cooperative waiter), retains
        // cooperative EOF ownership (never sending SIGKILL), and reaps once the helper releases!
        {
            let helpers_sf5 = root.path().join("helpers-sf5");
            populate_valid_helper_tree(&helpers_sf5, false);
            let hold_eof_gate = root.path().join("hold-eof.gate");
            let helper_pid_file = root.path().join("sf5-helper.pid");
            let eof_handshake = root.path().join("cooperative-eof.done");
            std::fs::write(&hold_eof_gate, "hold").unwrap();
            std::fs::write(
                helpers_sf5.join("start"),
                format!(
                    concat!(
                        "#!/usr/bin/env python3\n",
                        "import json, os, pathlib, select, socket, sys, time\n",
                        "pathlib.Path({pf:?}).write_text(str(os.getpid()))\n",
                        "sdir = pathlib.Path({st:?}) / f'sf5-{{os.getpid()}}'\n",
                        "os.mkdir(sdir, 0o700)\n",
                        "cs = socket.socket(socket.AF_UNIX)\n",
                        "cs.bind(str(sdir / 'control.sock'))\n",
                        "os.chmod(sdir / 'control.sock', 0o600)\n",
                        "cs.listen(2)\n",
                        "sd_st, cs_st = os.lstat(sdir), os.lstat(sdir / 'control.sock')\n",
                        "rec = json.dumps({{'v':1,'dir':str(sdir),'dir_dev':sd_st.st_dev,'dir_ino':sd_st.st_ino,",
                        "'control_dev':cs_st.st_dev,'control_ino':cs_st.st_ino,'width':640,'height':480,",
                        "'tablet':False,'xwayland':False}}, separators=(',',':')).encode() + b'\\n'\n",
                        "os.write(1, rec); os.close(1)\n",
                        "cs.setblocking(False)\n",
                        "while True:\n",
                        "    r, _, _ = select.select([cs, 0], [], [], 0.02)\n",
                        "    if 0 in r and not os.read(0, 64):\n",
                        "        break\n",
                        "    if cs in r:\n",
                        "        c, _ = cs.accept()\n",
                        "        if json.loads(c.recv(1024).decode()) == ['info']:\n",
                        "            c.sendall(b'+{{\"backend\":\"sway\",\"width\":640,\"height\":480}}\\n')\n",
                        "        c.close()\n",
                        "cs.close()\n",
                        "dl = time.monotonic() + 4.0\n",
                        "while pathlib.Path({hg:?}).exists() and time.monotonic() < dl:\n",
                        "    time.sleep(0.01)\n",
                        "__import__('shutil').rmtree(sdir, ignore_errors=True)\n",
                        "pathlib.Path({eh:?}).write_text('ok')\n",
                    ),
                    pf = helper_pid_file.display().to_string(),
                    st = state_dir.display().to_string(),
                    hg = hold_eof_gate.display().to_string(),
                    eh = eof_handshake.display().to_string(),
                ),
            )
            .unwrap();
            std::fs::set_permissions(helpers_sf5.join("start"), std::fs::Permissions::from_mode(0o755))
                .unwrap();

            let mut cfg_sf5 = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
            cfg_sf5.libdir_override = Some(helpers_sf5.into_os_string());
            cfg_sf5.shutdown_budget = Duration::from_millis(120);
            let backend_sf5 = LazyPrivateBackend::new(cfg_sf5);
            // Install a disconnected reaper sender BEFORE spawn so `ensure_reaper_sender` hands it
            // to `OwnedChildGuard` and `cleanup_owned_child` exercises the disconnected fallback!
            let (dead_tx, dead_rx) = std::sync::mpsc::channel::<ReapJob>();
            drop(dead_rx);
            *backend_sf5.inner.reaper.lock().unwrap() = Some(dead_tx);

            backend_sf5
                .ensure_started("ping", || false, std::future::pending(), &shut_rx, |_| Ok((1, 1)))
                .await
                .unwrap();
            let coop_pid: u32 = std::fs::read_to_string(&helper_pid_file).unwrap().trim().parse().unwrap();

            let t_shut = Instant::now();
            let shut_err = tokio::time::timeout(Duration::from_millis(800), backend_sf5.finish_shutdown())
                .await
                .expect("finish_shutdown blocked on disconnected-reaper cooperative fallback!")
                .expect_err("finish_shutdown must report budget timeout when helper holds past budget");
            assert!(
                shut_err.to_string().contains("exceeded") && t_shut.elapsed() < Duration::from_millis(700),
                "{shut_err:#} ({:?})",
                t_shut.elapsed()
            );
            assert!(
                !eof_handshake.exists(),
                "helper had already exited before release gate; test did not hold past budget!"
            );
            std::fs::remove_file(&hold_eof_gate).unwrap();
            let reap_dl = Instant::now() + Duration::from_secs(2);
            while (!eof_handshake.is_file() || Path::new(&format!("/proc/{coop_pid}")).exists())
                && Instant::now() < reap_dl
            {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            assert!(
                eof_handshake.is_file(),
                "disconnected-reaper fallback killed helper before cooperative cleanup finished!"
            );
            assert!(
                !Path::new(&format!("/proc/{coop_pid}")).exists(),
                "disconnected-reaper fallback failed to reap helper {coop_pid}!"
            );
        }

        // 5. R3 SF3 + R4 Blocker #4 + R4 SF6:
        // (a) While a reaped launcher is paused inside the stderr drain window (`stderr_drain_barrier`)
        // with `control.sock` STILL intact on disk, BOTH pre-commit commit AND post-commit
        // observation/publication fail immediately (`alive_flag == false`), and `doctor` acquires
        // the final stderr detail after the drain finishes;
        // (b) `format_sticky_error_parts` prints a short tail ONCE (no duplicate tail with cleanup
        // status) and preserves the newest terminal marker even after a full early 5 KiB snapshot!
        {
            let helpers_sf3 = root.path().join("helpers-sf3");
            populate_valid_helper_tree(&helpers_sf3, false);
            let crash_now = root.path().join("crash-now");
            let precommit_crash = root.path().join("precommit-crash");
            let drain_write_gate = root.path().join("drain-write.gate");
            let drain_write_ack = root.path().join("drain-write.ack");
            std::fs::write(
                helpers_sf3.join("start"),
                format!(
                    concat!(
                        "#!/usr/bin/env python3\n",
                        "import json, os, pathlib, select, socket, subprocess, sys, time\n",
                        "sdir = pathlib.Path({st:?}) / f'sf3-{{os.getpid()}}'\n",
                        "os.mkdir(sdir, 0o700)\n",
                        "cs = socket.socket(socket.AF_UNIX)\n",
                        "cs.bind(str(sdir / 'control.sock'))\n",
                        "os.chmod(sdir / 'control.sock', 0o600)\n",
                        "cs.listen(2)\n",
                        "sd_st, cs_st = os.lstat(sdir), os.lstat(sdir / 'control.sock')\n",
                        "rec = json.dumps({{'v':1,'dir':str(sdir),'dir_dev':sd_st.st_dev,'dir_ino':sd_st.st_ino,",
                        "'control_dev':cs_st.st_dev,'control_ino':cs_st.st_ino,'width':640,'height':480,",
                        "'tablet':False,'xwayland':False}}, separators=(',',':')).encode() + b'\\n'\n",
                        "os.write(1, rec); os.close(1)\n",
                        "cs.setblocking(False)\n",
                        "served_info = False\n",
                        "while not pathlib.Path({cr:?}).exists():\n",
                        "    r, _, _ = select.select([cs], [], [], 0.01)\n",
                        "    if r:\n",
                        "        c, _ = cs.accept()\n",
                        "        if json.loads(c.recv(1024).decode()) == ['info']:\n",
                        "            c.sendall(b'+{{\"backend\":\"sway\",\"width\":640,\"height\":480}}\\n')\n",
                        "            served_info = True\n",
                        "        c.close()\n",
                        "        if served_info and pathlib.Path({pcr:?}).exists():\n",
                        "            break\n",
                        "# Keep control.sock intact on disk and spawn a gated stderr writer!\n",
                        "w_code = (\n",
                        "    'import os, pathlib, time\\n'\n",
                        "    f'g = pathlib.Path({dwg:?})\\n'\n",
                        "    f'a = pathlib.Path({dwa:?})\\n'\n",
                        "    'dl = time.monotonic() + 2.0\\n'\n",
                        "    'while not g.exists() and time.monotonic() < dl:\\n'\n",
                        "    '    time.sleep(0.005)\\n'\n",
                        "    'assert g.exists(), \"drain_write_gate timed out\"\\n'\n",
                        "    'os.write(2, b\"DISTINCT_TERMINAL_STDERR_TAIL\\\\n\")\\n'\n",
                        "    'os.close(2)\\n'\n",
                        "    'a.write_text(\"1\")\\n'\n",
                        ")\n",
                        "subprocess.Popen([sys.executable, '-c', w_code])\n",
                        "sys.exit(7)\n",
                    ),
                    st = state_dir.display().to_string(),
                    cr = crash_now.display().to_string(),
                    pcr = precommit_crash.display().to_string(),
                    dwg = drain_write_gate.display().to_string(),
                    dwa = drain_write_ack.display().to_string(),
                ),
            )
            .unwrap();
            std::fs::set_permissions(helpers_sf3.join("start"), std::fs::Permissions::from_mode(0o755))
                .unwrap();

            // (a1) Pre-commit exit during pin window: pause worker inside `stderr_drain_barrier`
            // (after `try_wait` reaped exit 7 while `control.sock` is still present!) and prove
            // `ensure_started` REFUSES commit!
            std::fs::write(&precommit_crash, "1").unwrap();
            let mut cfg_pre_b4 =
                LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
            cfg_pre_b4.libdir_override = Some(helpers_sf3.clone().into_os_string());
            let backend_pre_b4 = Arc::new(LazyPrivateBackend::new(cfg_pre_b4));
            let (pin_ent_tx, pin_ent_rx) = std::sync::mpsc::sync_channel(1);
            let (pin_res_tx, pin_res_rx) = std::sync::mpsc::sync_channel(1);
            *backend_pre_b4.inner.pre_pin_probe_barrier.lock().unwrap() = Some(SyncStageBarrier {
                entered: Arc::new(pin_ent_tx),
                resume: Arc::new(Mutex::new(pin_res_rx)),
            });
            let (dr_ent_tx, dr_ent_rx) = std::sync::mpsc::sync_channel(1);
            let (dr_res_tx, dr_res_rx) = std::sync::mpsc::sync_channel(1);
            *backend_pre_b4.inner.stderr_drain_barrier.lock().unwrap() = Some(SyncStageBarrier {
                entered: Arc::new(dr_ent_tx),
                resume: Arc::new(Mutex::new(dr_res_rx)),
            });
            let b_pre = backend_pre_b4.clone();
            let srx_pre = shut_rx.clone();
            let pre_task = tokio::spawn(async move {
                b_pre.ensure_started("ping", || false, std::future::pending(), &srx_pre, |_| Ok((1, 1))).await
            });
            tokio::task::spawn_blocking(move || pin_ent_rx.recv_timeout(Duration::from_secs(3)).unwrap())
                .await
                .unwrap();
            // Wait until worker observes exit 7 and pauses inside `stderr_drain_barrier` BEFORE
            // releasing `pre_pin_probe_barrier`!
            tokio::task::spawn_blocking(move || dr_ent_rx.recv_timeout(Duration::from_secs(3)).unwrap())
                .await
                .unwrap();
            let _ = pin_res_tx.send(());
            let pre_err = tokio::time::timeout(Duration::from_secs(2), pre_task)
                .await
                .expect("pre-commit admission hung while worker was in stderr drain!")
                .unwrap()
                .err()
                .expect("reaped launcher with intact control.sock was committed during stderr drain!");
            assert!(pre_err.message.contains("exited"), "{}", pre_err.message);
            std::fs::write(&drain_write_gate, "1").unwrap();
            let ack1_dl = Instant::now() + Duration::from_secs(2);
            while !drain_write_ack.is_file() {
                assert!(Instant::now() < ack1_dl, "pre-commit gated stderr writer never wrote ack!");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let _ = dr_res_tx.send(());
            let _ = backend_pre_b4.finish_shutdown().await;
            std::fs::remove_file(&precommit_crash).unwrap();
            let _ = std::fs::remove_file(&drain_write_gate);
            let _ = std::fs::remove_file(&drain_write_ack);

            // (a2) Post-commit Running exit: pause worker inside `stderr_drain_barrier` with
            // `control.sock` intact on disk, prove BOTH `is_committed_pin_still_live_fast` AND
            // `observe_committed_pin` reject publication immediately during the drain, then release
            // and verify `current_failed_doctor` acquires `DISTINCT_TERMINAL_STDERR_TAIL`!
            let mut cfg_sf3 = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
            cfg_sf3.libdir_override = Some(helpers_sf3.into_os_string());
            let backend_sf3 = LazyPrivateBackend::new(cfg_sf3);
            let (rdr_ent_tx, rdr_ent_rx) = std::sync::mpsc::sync_channel(1);
            let (rdr_res_tx, rdr_res_rx) = std::sync::mpsc::sync_channel(1);
            *backend_sf3.inner.stderr_drain_barrier.lock().unwrap() = Some(SyncStageBarrier {
                entered: Arc::new(rdr_ent_tx),
                resume: Arc::new(Mutex::new(rdr_res_rx)),
            });
            let committed_pin = Arc::new(Mutex::new(None));
            let cp_slot = committed_pin.clone();
            backend_sf3
                .ensure_started(
                    "ping",
                    || false,
                    std::future::pending(),
                    &shut_rx,
                    move |desk| {
                        let id = desk.socket_pin_id();
                        *cp_slot.lock().unwrap() = Some(id);
                        Ok(id)
                    },
                )
                .await
                .unwrap();
            let pin_id = committed_pin.lock().unwrap().unwrap();
            std::fs::write(&crash_now, "1").unwrap();
            tokio::task::spawn_blocking(move || rdr_ent_rx.recv_timeout(Duration::from_secs(3)).unwrap())
                .await
                .unwrap();
            // Worker is paused BEFORE `drain_and_join_bounded` while `control.sock` still exists!
            assert!(
                !backend_sf3.is_committed_pin_still_live_fast(pin_id),
                "reaped launcher stayed alive_flag=true during stderr drain!"
            );
            assert!(
                matches!(backend_sf3.observe_committed_pin(pin_id), CommittedPinObservation::Exited(_)),
                "observe_committed_pin allowed stale publication during stderr drain!"
            );
            let prov_doc = backend_sf3.current_failed_doctor(None);
            assert!(
                !prov_doc.contains("DISTINCT_TERMINAL_STDERR_TAIL"),
                "terminal marker was already in provisional snapshot before gate release: {prov_doc}"
            );
            std::fs::write(&drain_write_gate, "1").unwrap();
            let ack2_dl = Instant::now() + Duration::from_secs(2);
            while !drain_write_ack.is_file() {
                assert!(Instant::now() < ack2_dl, "gated stderr writer never wrote ack!");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let _ = rdr_res_tx.send(());

            let wait_sf3 = Instant::now() + Duration::from_secs(2);
            let doc_sf3 = loop {
                let d = backend_sf3.current_failed_doctor(None);
                if d.contains("DISTINCT_TERMINAL_STDERR_TAIL") {
                    break d;
                }
                assert!(Instant::now() < wait_sf3, "terminal stderr tail missing from doctor: {d}");
                tokio::time::sleep(Duration::from_millis(15)).await;
            };
            assert!(doc_sf3.contains("7") && doc_sf3.contains("DISTINCT_TERMINAL_STDERR_TAIL"), "{doc_sf3}");
            let _ = backend_sf3.finish_shutdown().await;

            // (b) R4 SF6: Single-copy tail multiplicity AND full early buffer + distinct end marker!
            let merged_once = format_sticky_error_parts(
                "private session replaced",
                None,
                Some("private desktop shutdown exited with exit status: 7"),
                " (SHORT_TAIL_ONCE)",
                false,
            );
            assert!(merged_once.contains("private session replaced"), "{merged_once}");
            assert!(merged_once.contains("exited with exit status: 7"), "{merged_once}");
            assert_eq!(
                merged_once.matches("SHORT_TAIL_ONCE").count(),
                1,
                "stderr tail was duplicated in merged error: {merged_once}"
            );

            let ring_full = Arc::new(Mutex::new(StderrRing {
                buf: "EARLY_FILLER_LINE\n"
                    .repeat(350)
                    .bytes()
                    .chain(b"DISTINCT_FINAL_END_MARKER\n".iter().copied())
                    .skip(2200)
                    .take(MAX_STDERR_TAIL_BYTES)
                    .collect(),
                closed: true,
            }));
            // Push `DISTINCT_FINAL_END_MARKER` at the very tail of a full `MAX_STDERR_TAIL_BYTES` ring:
            {
                let mut g = ring_full.lock().unwrap();
                g.buf.clear();
                for &b in "EARLY_FILLER_LINE\n".repeat(400).as_bytes() {
                    if g.buf.len() >= MAX_STDERR_TAIL_BYTES {
                        g.buf.pop_front();
                    }
                    g.buf.push_back(b);
                }
                for &b in b"DISTINCT_FINAL_END_MARKER\n" {
                    if g.buf.len() >= MAX_STDERR_TAIL_BYTES {
                        g.buf.pop_front();
                    }
                    g.buf.push_back(b);
                }
            }
            let newest_tail = format_stderr_ring(&ring_full);
            let merged_overflow = format_sticky_error_parts(
                "decode private desktop readiness JSON",
                None,
                Some("failed lazy desktop cleanup exited with exit status: 7"),
                &newest_tail,
                false,
            );
            assert_eq!(merged_overflow.matches("DISTINCT_FINAL_END_MARKER").count(), 1, "{merged_overflow}");
        }
    }
}
