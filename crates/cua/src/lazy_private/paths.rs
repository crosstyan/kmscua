use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};

use super::LazyPrivateConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedHelperDir {
    pub dir: PathBuf,
    pub start_path: PathBuf,
    pub control_path: PathBuf,
    pub control_str: String,
}

#[derive(Debug, Clone)]
pub struct LaunchEnv {
    pub helper: ValidatedHelperDir,
    pub python: PathBuf,
    pub controlled_path: String,
    pub xdg_runtime_dir: Option<String>,
}

fn check_clean_utf8(path: &Path, label: &str) -> Result<String> {
    let text = path.to_str().with_context(|| format!("{label} path is not valid UTF-8"))?;
    ensure!(!text.is_empty(), "{label} path cannot be empty");
    ensure!(!text.chars().any(char::is_control), "{label} path contains control characters");
    Ok(text.to_owned())
}

fn is_system_path(dir: &Path) -> bool {
    let mut comps = dir.components();
    matches!(comps.next(), Some(Component::RootDir))
        && matches!(
            comps.next(),
            Some(Component::Normal(first)) if matches!(first.to_str(), Some("usr" | "lib" | "lib64" | "bin" | "sbin" | "opt" | "etc"))
        )
}

fn check_owner(meta: &std::fs::Metadata, uid: u32, require_root: bool, path: &Path) -> Result<()> {
    let ok = if require_root { meta.uid() == 0 } else { meta.uid() == 0 || meta.uid() == uid };
    ensure!(ok, "untrusted owner (uid {}) on {}", meta.uid(), path.display());
    Ok(())
}

pub(crate) fn validate_dir_components(
    dir: &Path,
    uid: u32,
    require_non_writable_leaf: bool,
    label: &str,
) -> Result<(PathBuf, std::fs::Metadata)> {
    let _ = check_clean_utf8(dir, label)?;
    ensure!(dir.is_absolute(), "{label} must be an absolute path: {}", dir.display());
    ensure!(
        !dir.components().any(|c| matches!(c, Component::ParentDir)),
        "dot-dot traversal refused in {label}"
    );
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
        check_owner(&meta, uid, false, &cur)?;
        let writable = (meta.mode() & 0o022) != 0;
        if is_leaf && require_non_writable_leaf {
            ensure!(!writable, "group/world-writable {label} directory refused: {}", cur.display());
        } else {
            ensure!(
                !writable || (meta.mode() & 0o1000) != 0,
                "writable non-sticky ancestor refused: {}",
                cur.display()
            );
        }
        if is_leaf {
            leaf_meta = Some(meta);
        }
    }
    Ok((cur, leaf_meta.unwrap()))
}

/// Validate the helper directory and its two entrypoints (`start` and `control`).
/// Internal Python modules, `.deps/usr`, and `tablet.so` are validated by `private-desktop/start`.
pub fn validate_helper_dir(
    raw_dir: &Path,
    uid: u32,
    check_live: &dyn Fn() -> Result<()>,
) -> Result<ValidatedHelperDir> {
    check_live()?;
    let (dir, leaf_meta) = validate_dir_components(raw_dir, uid, true, "private-desktop helper")?;
    let require_root = is_system_path(&dir) || (uid != 0 && leaf_meta.uid() == 0);
    check_owner(&leaf_meta, uid, require_root, &dir)?;

    for name in ["start", "control"] {
        check_live()?;
        let p = dir.join(name);
        let _ = check_clean_utf8(&p, name)?;
        let meta =
            p.symlink_metadata().with_context(|| format!("missing required helper {}", p.display()))?;
        ensure!(
            !meta.file_type().is_symlink() && meta.is_file(),
            "helper must be a regular file: {}",
            p.display()
        );
        check_owner(&meta, uid, require_root, &p)?;
        ensure!((meta.mode() & 0o022) == 0, "writable helper executable refused: {}", p.display());
        ensure!((meta.mode() & 0o111) != 0, "helper is not executable: {}", p.display());
    }

    let start_path = dir.join("start");
    let control_path = dir.join("control");
    let control_str = check_clean_utf8(&control_path, "control")?;
    Ok(ValidatedHelperDir { dir, start_path, control_path, control_str })
}

fn try_existing_helper(
    path: &Path,
    uid: u32,
    label: &str,
    check_live: &dyn Fn() -> Result<()>,
) -> Result<Option<ValidatedHelperDir>> {
    match path.symlink_metadata() {
        Ok(_) => validate_helper_dir(path, uid, check_live)
            .with_context(|| format!("invalid {label} helpers at {}", path.display()))
            .map(Some),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("inspect {}", path.display())),
    }
}

pub fn resolve_helper_dir(
    override_env: Option<&OsStr>,
    canonical_exe: &Path,
    uid: u32,
    check_live: &dyn Fn() -> Result<()>,
) -> Result<ValidatedHelperDir> {
    check_live()?;
    if let Some(raw_ov) = override_env {
        let ov = raw_ov.to_str().context("KMSCUA_PRIVATE_LIBDIR is not valid UTF-8")?;
        ensure!(!ov.is_empty() && !ov.chars().any(char::is_control), "invalid KMSCUA_PRIVATE_LIBDIR");
        let ov_path = Path::new(ov);
        ensure!(ov_path.is_absolute(), "KMSCUA_PRIVATE_LIBDIR must be absolute: {ov}");
        return validate_helper_dir(ov_path, uid, check_live)
            .context("invalid KMSCUA_PRIVATE_LIBDIR override");
    }

    if let Some(prefix) = canonical_exe.parent().and_then(Path::parent) {
        if let Some(h) =
            try_existing_helper(&prefix.join("lib/kmscua/private-desktop"), uid, "installed", check_live)?
        {
            return Ok(h);
        }
    }

    let profile = canonical_exe.parent();
    let target = profile.and_then(Path::parent);
    let repo = target.and_then(Path::parent);
    let is_dev_bin = canonical_exe.file_name() == Some(OsStr::new("cua"))
        && matches!(profile.and_then(Path::file_name).and_then(OsStr::to_str), Some("debug" | "release"))
        && target.and_then(Path::file_name) == Some(OsStr::new("target"));
    if let Some(repo_dir) = repo.filter(|_| is_dev_bin) {
        if let Some(h) = try_existing_helper(&repo_dir.join("private-desktop"), uid, "checkout", check_live)?
        {
            return Ok(h);
        }
    }

    bail!(
        "private-desktop helpers not found relative to {} (install via packaging/install.sh or set KMSCUA_PRIVATE_LIBDIR=/abs/path/to/private-desktop)",
        canonical_exe.display()
    )
}

fn validate_trusted_python(cand: &Path, uid: u32) -> Result<PathBuf> {
    let lmeta = cand.symlink_metadata()?;
    check_owner(&lmeta, uid, is_system_path(cand), cand)?;
    let real = std::fs::canonicalize(cand)?;
    let _ = check_clean_utf8(&real, "python3")?;
    let parent = real.parent().context("python3 has no parent")?;
    let _ = validate_dir_components(parent, uid, true, "python3 parent")?;
    let rmeta = real.symlink_metadata()?;
    ensure!(
        !rmeta.file_type().is_symlink()
            && rmeta.is_file()
            && (rmeta.mode() & 0o022) == 0
            && (rmeta.mode() & 0o111) != 0,
        "{} failed mode check",
        real.display()
    );
    check_owner(&rmeta, uid, is_system_path(&real), &real)?;
    Ok(real)
}

pub(crate) fn resolve_trusted_python_with(uid: u32, raw_path: Option<&OsStr>) -> Result<PathBuf> {
    let mut cands = vec![PathBuf::from("/usr/bin/python3"), PathBuf::from("/usr/local/bin/python3")];
    if let Some(raw) = raw_path {
        for entry in std::env::split_paths(raw).filter(|p| p.is_absolute()) {
            let c = entry.join("python3");
            if !cands.contains(&c) {
                cands.push(c);
            }
        }
    }
    let mut last_err = None;
    for cand in cands {
        match validate_trusted_python(&cand, uid) {
            Ok(real) => return Ok(real),
            Err(e)
                if e.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == ErrorKind::NotFound) => {}
            Err(e) => last_err = Some(format!("{}: {e:#}", cand.display())),
        }
    }
    match last_err {
        Some(detail) => bail!("no trusted python3 interpreter found ({detail})"),
        None => bail!("python3 not found in /usr/bin, /usr/local/bin or PATH"),
    }
}

fn validate_trusted_path_entry(p: &Path, uid: u32, require_root: bool) -> Option<String> {
    let s = p
        .to_str()
        .filter(|s| p.is_absolute() && !s.is_empty() && !s.chars().any(|c| c.is_control() || c == ':'))?;
    let lmeta = p.symlink_metadata().ok()?;
    check_owner(&lmeta, uid, require_root || is_system_path(p), p).ok()?;
    let real = std::fs::canonicalize(p).ok()?;
    let real_s = real.to_str().filter(|r| !r.is_empty() && !r.chars().any(|c| c.is_control() || c == ':'))?;
    let (_, rmeta) = validate_dir_components(&real, uid, true, "PATH").ok()?;
    check_owner(&rmeta, uid, require_root || is_system_path(&real), &real).ok()?;
    let _ = s;
    Some(real_s.to_owned())
}

pub(crate) fn build_controlled_path_with(uid: u32, raw_path: Option<&OsStr>) -> Result<String> {
    let mut dirs = Vec::new();
    for def in ["/usr/local/bin", "/usr/bin", "/bin"] {
        if let Some(valid) = validate_trusted_path_entry(Path::new(def), uid, true) {
            if !dirs.contains(&valid) {
                dirs.push(valid);
            }
        }
    }
    ensure!(!dirs.is_empty(), "no trusted system PATH directories passed ownership/mode validation");
    if let Some(raw) = raw_path {
        for p in std::env::split_paths(raw) {
            if let Some(valid) = validate_trusted_path_entry(&p, uid, false) {
                if !dirs.contains(&valid) {
                    dirs.push(valid);
                }
            }
        }
    }
    Ok(dirs.join(":"))
}

fn validated_xdg_runtime_dir(uid: u32) -> Option<String> {
    let text = std::env::var_os("XDG_RUNTIME_DIR")?.into_string().ok()?;
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    let (_, meta) = validate_dir_components(Path::new(&text), uid, true, "XDG_RUNTIME_DIR").ok()?;
    (meta.uid() == uid && (meta.mode() & 0o077) == 0).then_some(text)
}

pub fn resolve_launch_env(cfg: &LazyPrivateConfig, check_live: &dyn Fn() -> Result<()>) -> Result<LaunchEnv> {
    check_live()?;
    let uid = std::fs::metadata("/proc/self").context("inspect /proc/self")?.uid();
    let raw_exe = std::env::current_exe().context("locate cua executable")?;
    let canonical_exe =
        std::fs::canonicalize(&raw_exe).with_context(|| format!("canonicalize {}", raw_exe.display()))?;
    check_live()?;
    let ov_env = cfg.libdir_override.clone().or_else(|| std::env::var_os("KMSCUA_PRIVATE_LIBDIR"));
    let helper = resolve_helper_dir(ov_env.as_deref(), &canonical_exe, uid, check_live)?;
    check_live()?;
    let env_path = std::env::var_os("PATH");
    let python = resolve_trusted_python_with(uid, env_path.as_deref())?;
    let controlled_path = build_controlled_path_with(uid, env_path.as_deref())?;
    let xdg_runtime_dir = validated_xdg_runtime_dir(uid);
    check_live()?;
    Ok(LaunchEnv { helper, python, controlled_path, xdg_runtime_dir })
}
