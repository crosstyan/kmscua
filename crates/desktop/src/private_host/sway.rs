use std::collections::{BTreeMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use kmscua::Rect;
use serde_json::{json, Value};

use crate::screencopy::capture_with_stop;

use super::paths::{
    check_unix_path, current_uid, diag, is_safe_path_str, open_session_dir, random_hex,
    validate_local_deps_usr, validate_trusted_executable_file, OwnedDir,
};
use super::procs::{is_aborted, StopControl};
use super::server::{connect_unix_interruptible, recv_exact_bounded, run_interruptible, sendall_bounded};

pub const MAX_APP_ENV_BYTES: usize = 4096;
pub const MAX_MEM_LIMIT_BYTES: u64 = 1024_u64 << 30;
pub const MAX_SWAY_IPC_BYTES: usize = 8 << 20;
const GUEST_BASE_ENV: &[&str] = &["PATH", "USER", "LANG", "LC_ALL", "TZ"];
const VALID_SWAY_NODE_TYPES: &[&str] = &["root", "output", "workspace", "con", "floating_con", "dockarea"];

pub type EnvMap = BTreeMap<OsString, OsString>;

pub fn new_app_id() -> Result<String> {
    random_hex(16)
}

pub fn parse_size(raw: Option<&str>) -> Result<(String, u32, u32)> {
    let text = raw.unwrap_or("1280x720");
    let mut parts = text.split(['x', 'X']);
    let (Some(w_s), Some(h_s), None) = (parts.next(), parts.next(), parts.next()) else {
        bail!("expected --size WIDTHxHEIGHT (two ASCII decimal integers)");
    };
    ensure!(
        !w_s.is_empty() && !h_s.is_empty() && w_s.bytes().chain(h_s.bytes()).all(|b| b.is_ascii_digit()),
        "expected --size WIDTHxHEIGHT (two ASCII decimal integers)"
    );
    let width: u32 = w_s.parse().context("invalid --size width")?;
    let height: u32 = h_s.parse().context("invalid --size height")?;
    ensure!(
        (160..=4096).contains(&width) && (120..=4096).contains(&height),
        "size {width}x{height} outside 160x120..4096x4096"
    );
    Ok((format!("{width}x{height}"), width, height))
}

pub fn parse_memory_limit(raw: &str, allow_zero: bool) -> Result<(String, u64)> {
    if allow_zero && raw == "0" {
        return Ok(("0".into(), 0));
    }
    let allowed =
        if allow_zero { "0 or positive integer with M or G" } else { "positive integer with M or G" };
    let Some((&unit, num)) = raw.as_bytes().split_last().filter(|(_, n)| !n.is_empty()) else {
        bail!("invalid memory limit {raw:?} (expected {allowed})");
    };
    let scale = match unit {
        b'M' => 1_u64 << 20,
        b'G' => 1_u64 << 30,
        _ => bail!("invalid memory limit {raw:?} (expected {allowed})"),
    };
    ensure!(
        matches!(num.first(), Some(b'1'..=b'9')) && num.iter().all(|b| b.is_ascii_digit()),
        "invalid memory limit {raw:?} (expected {allowed})"
    );
    let count: u64 = std::str::from_utf8(num)
        .unwrap()
        .parse()
        .with_context(|| format!("memory limit out of range: {raw:?}"))?;
    let total = count.checked_mul(scale).with_context(|| format!("memory limit out of range: {raw:?}"))?;
    ensure!(total > 0 && total <= MAX_MEM_LIMIT_BYTES, "memory limit out of range: {raw:?}");
    Ok((format!("{count}{}", char::from(unit)), total))
}

pub fn raise_oom_score_adj(target: i32) {
    let p = Path::new("/proc/self/oom_score_adj");
    if let Ok(raw) = fs::read_to_string(p) {
        if let Ok(cur) = raw.trim().parse::<i32>() {
            if cur < target {
                let _ = fs::write(p, format!("{target}\n"));
            }
        }
    }
}

pub fn dbus_config(address: &str) -> String {
    format!(
        "<busconfig>\n\
         <listen>{address}</listen><type>session</type><auth>EXTERNAL</auth>\n\
         <policy context=\"default\">\n\
         <allow send_destination=\"*\"/><allow receive_sender=\"*\"/><allow own=\"*\"/>\n\
         </policy>\n\
         </busconfig>"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppEnv {
    pub id: String,
    pub runtime: PathBuf,
    pub home: PathBuf,
    pub wayland: String,
    pub sway: String,
    pub dbus: String,
    pub display: Option<String>,
    pub scope: Option<String>,
}

fn is_hex32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_display(s: &str) -> bool {
    s.strip_prefix(':').is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn validate_dir_field(value: &Value, field: &str) -> Result<PathBuf> {
    let s = value.as_str().with_context(|| format!("invalid app-env {field}"))?;
    let p = Path::new(s);
    ensure!(
        !s.is_empty()
            && is_safe_path_str(s)
            && p.is_absolute()
            && !p.components().any(|c| matches!(c, Component::ParentDir)),
        "invalid app-env {field}"
    );
    let owned =
        open_session_dir(p, false, false, false).with_context(|| format!("invalid app-env {field}"))?;
    Ok(owned.path)
}

fn validate_sock_name(rt: &OwnedDir, value: &Value, field: &str, uid: u32) -> Result<String> {
    let s = value.as_str().with_context(|| format!("invalid app-env {field} basename"))?;
    ensure!(
        !s.is_empty() && !s.contains('/') && !s.contains('\0') && s != "." && s != "..",
        "invalid app-env {field} basename"
    );
    check_unix_path(&rt.path.join(s))?;
    let dir_fd = rt.as_fd().context("runtime dir closed")?;
    let st = rustix::fs::statat(dir_fd, s, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        .map_err(std::io::Error::from)
        .with_context(|| format!("missing private socket for {field}"))?;
    ensure!(
        rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::Socket && st.st_uid == uid,
        "expected owned Unix socket for {field}"
    );
    Ok(s.to_owned())
}

pub fn validate_app_env(raw: &[u8]) -> Result<AppEnv> {
    ensure!(!raw.is_empty() && raw.len() <= MAX_APP_ENV_BYTES, "invalid or oversized app-env response");
    let data: Value = serde_json::from_slice(raw).context("malformed app-env JSON")?;
    let obj = data.as_object().context("unsupported app-env version")?;
    ensure!(obj.get("v").and_then(Value::as_u64) == Some(1), "unsupported app-env version");
    for k in ["v", "id", "runtime", "home", "wayland", "sway", "dbus", "display", "scope"] {
        ensure!(obj.contains_key(k), "incomplete app-env response missing key: {k}");
    }
    let id = obj["id"].as_str().filter(|s| is_hex32(s)).context("invalid app-env id")?.to_owned();
    let uid = current_uid();
    let runtime = validate_dir_field(&obj["runtime"], "runtime")?;
    let home = validate_dir_field(&obj["home"], "home")?;
    let rt_dir = open_session_dir(&runtime, false, false, false)?;
    let wayland = validate_sock_name(&rt_dir, &obj["wayland"], "wayland", uid)?;
    let sway = validate_sock_name(&rt_dir, &obj["sway"], "sway", uid)?;
    let dbus = validate_sock_name(&rt_dir, &obj["dbus"], "dbus", uid)?;
    drop(rt_dir);
    let display = match &obj["display"] {
        Value::Null => None,
        Value::String(s) if is_valid_display(s) => Some(s.clone()),
        _ => bail!("invalid app-env display"),
    };
    let scope = match &obj["scope"] {
        Value::Null => None,
        Value::String(s) if *s == format!("cua-{id}.scope") => Some(s.clone()),
        _ => bail!("invalid app-env scope"),
    };
    Ok(AppEnv { id, runtime, home, wayland, sway, dbus, display, scope })
}

#[allow(clippy::too_many_arguments)]
pub fn build_guest_env(
    runtime: &Path,
    home: &Path,
    local_deps: Option<&Path>,
    dbus_name: &str,
    wayland_path: Option<&Path>,
    sway_path: Option<&Path>,
    display: Option<&str>,
    app_id: Option<&str>,
    base_env: Option<&EnvMap>,
) -> Result<EnvMap> {
    let uid = current_uid();
    let deps = validate_local_deps_usr(local_deps, uid)?;
    let mut env = EnvMap::new();
    for &k in GUEST_BASE_ENV {
        let val = match base_env {
            Some(src) => src.get(OsStr::new(k)).cloned(),
            None => std::env::var_os(k),
        };
        if let Some(v) = val {
            env.insert(OsString::from(k), v);
        }
    }
    let mut dbus_addr = OsString::from("unix:path=");
    dbus_addr.push(runtime.join(dbus_name));
    env.insert("HOME".into(), home.as_os_str().to_owned());
    env.insert("XDG_RUNTIME_DIR".into(), runtime.as_os_str().to_owned());
    env.insert("XDG_SESSION_TYPE".into(), "wayland".into());
    env.insert("DBUS_SESSION_BUS_ADDRESS".into(), dbus_addr);
    env.insert("GTK_USE_PORTAL".into(), "0".into());
    env.insert("GDK_BACKEND".into(), "wayland".into());
    env.insert("QT_QPA_PLATFORM".into(), "wayland".into());
    env.insert("MOZ_ENABLE_WAYLAND".into(), "1".into());
    env.insert("GSK_RENDERER".into(), "cairo".into());
    env.insert("GTK_A11Y".into(), "none".into());
    env.insert("WLR_BACKENDS".into(), "headless".into());
    env.insert("WLR_RENDERER".into(), "pixman".into());
    env.insert("WLR_HEADLESS_OUTPUTS".into(), "1".into());
    env.insert("WLR_LIBINPUT_NO_DEVICES".into(), "1".into());

    if let Some(d) = deps {
        let mut new_path = d.join("bin").into_os_string();
        if let Some(existing) = env.get(OsStr::new("PATH")).filter(|v| !v.is_empty()) {
            new_path.push(":");
            new_path.push(existing);
        }
        env.insert("PATH".into(), new_path);
        env.insert("LD_LIBRARY_PATH".into(), d.join("lib").into_os_string());
    }
    if let Some(sp) = sway_path {
        env.insert("SWAYSOCK".into(), sp.as_os_str().to_owned());
    }
    if let Some(wp) = wayland_path {
        env.insert("WAYLAND_DISPLAY".into(), wp.as_os_str().to_owned());
    }
    if let Some(disp) = display {
        env.insert("DISPLAY".into(), disp.into());
        env.remove(OsStr::new("GDK_BACKEND"));
        env.remove(OsStr::new("QT_QPA_PLATFORM"));
        env.remove(OsStr::new("MOZ_ENABLE_WAYLAND"));
    }
    if let Some(id) = app_id {
        env.insert("KMSCUA_APP_ID".into(), id.into());
    }
    Ok(env)
}

pub fn which_in_path(tool: impl AsRef<OsStr>, path_env: &OsStr) -> Option<PathBuf> {
    let tool = tool.as_ref();
    if tool.is_empty() {
        return None;
    }
    if tool.as_bytes().contains(&b'/') {
        let p = PathBuf::from(tool);
        return is_executable_file(&p).then_some(p);
    }
    for dir in std::env::split_paths(path_env) {
        let cand = dir.join(tool);
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

pub fn read_elf64_pt_interp(path: &Path) -> Option<PathBuf> {
    let mut f = File::open(path).ok()?;
    let sz = f.metadata().ok()?.size();
    if sz < 64 {
        return None;
    }
    let mut ehdr = [0u8; 64];
    f.read_exact(&mut ehdr).ok()?;
    if &ehdr[0..4] != b"\x7fELF" || ehdr[4] != 2 || ehdr[5] != 1 {
        return None;
    }
    let phoff = u64::from_le_bytes(ehdr[32..40].try_into().ok()?);
    let phent = u16::from_le_bytes(ehdr[54..56].try_into().ok()?) as u64;
    let phnum = u16::from_le_bytes(ehdr[56..58].try_into().ok()?) as u64;
    if phent < 56 || !(1..=128).contains(&phnum) {
        return None;
    }
    let table_end = phoff.checked_add(phnum.checked_mul(phent)?)?;
    if table_end > sz {
        return None;
    }
    let mut ph = vec![0u8; phent as usize];
    for i in 0..phnum {
        f.seek(SeekFrom::Start(phoff + i * phent)).ok()?;
        f.read_exact(&mut ph).ok()?;
        let ptype = u32::from_le_bytes(ph[0..4].try_into().ok()?);
        let poff = u64::from_le_bytes(ph[8..16].try_into().ok()?);
        let pfilesz = u64::from_le_bytes(ph[32..40].try_into().ok()?);
        if ptype == 3 {
            if !(2..=4096).contains(&pfilesz) || poff.checked_add(pfilesz)? > sz {
                return None;
            }
            let mut raw = vec![0u8; pfilesz as usize];
            f.seek(SeekFrom::Start(poff)).ok()?;
            f.read_exact(&mut raw).ok()?;
            if raw.last() == Some(&0) && !raw[..raw.len() - 1].contains(&0) {
                let s = OsStr::from_bytes(&raw[..raw.len() - 1]);
                let p = PathBuf::from(s);
                return p.is_absolute().then_some(p);
            }
            return None;
        }
    }
    None
}

pub(crate) fn has_file_capabilities_with(
    real_exe: &Path,
    require_cap_drop: bool,
    get_xattr: impl FnOnce(&Path) -> std::io::Result<usize>,
    list_xattr: impl FnOnce(&Path) -> std::io::Result<Vec<u8>>,
) -> Result<bool> {
    let mut reasons = Vec::new();
    match get_xattr(real_exe) {
        Ok(n) => return Ok(n > 0),
        Err(e) => match e.raw_os_error() {
            Some(libc::ENODATA | libc::EOPNOTSUPP) => return Ok(false),
            Some(libc::ERANGE) => return Ok(true),
            Some(libc::ENOSYS) => reasons.push(format!("getxattr ENOSYS ({e})")),
            _ => bail!("cannot inspect security.capability on {}: {e}", real_exe.display()),
        },
    }
    match list_xattr(real_exe) {
        Ok(list) => {
            return Ok(list.split(|&b| b == 0).any(|entry| entry == b"security.capability"));
        }
        Err(e) => match e.raw_os_error() {
            Some(libc::EOPNOTSUPP) => return Ok(false),
            Some(libc::ENOSYS) => reasons.push(format!("listxattr ENOSYS ({e})")),
            _ => bail!("cannot list xattrs on {}: {e}", real_exe.display()),
        },
    }
    let detail = if reasons.is_empty() { "xattr API unavailable".into() } else { reasons.join(", ") };
    if require_cap_drop {
        bail!("cannot verify absence of file capabilities on {} ({detail})", real_exe.display());
    }
    Ok(false)
}

pub fn has_file_capabilities(real_exe: &Path, require_cap_drop: bool) -> Result<bool> {
    let cpath = CString::new(real_exe.as_os_str().as_bytes())
        .with_context(|| format!("NUL byte in path {}", real_exe.display()))?;
    let cname = CString::new("security.capability").unwrap();
    has_file_capabilities_with(
        real_exe,
        require_cap_drop,
        |_| {
            let mut buf = [0u8; 256];
            let rc = unsafe {
                libc::lgetxattr(cpath.as_ptr(), cname.as_ptr(), buf.as_mut_ptr().cast(), buf.len())
            };
            if rc < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(rc as usize)
            }
        },
        |_| {
            let sz = unsafe { libc::llistxattr(cpath.as_ptr(), std::ptr::null_mut(), 0) };
            if sz < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut buf = vec![0u8; sz as usize];
            if sz > 0 {
                let got = unsafe { libc::llistxattr(cpath.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
                if got < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                buf.truncate(got as usize);
            }
            Ok(buf)
        },
    )
}

pub fn sway_launch_argv(
    sway_bin: &Path,
    env: &EnvMap,
    uid: u32,
    require_cap_drop: bool,
    stop: &StopControl,
) -> Result<Vec<OsString>> {
    let has_caps = |p: &Path, req: bool| has_file_capabilities(p, req);
    let probe = |cmd: &[OsString], probe_env: &EnvMap| -> Result<()> {
        let _ = run_interruptible(cmd, probe_env, None, Duration::from_secs(2), Some(stop))?;
        Ok(())
    };
    sway_launch_argv_with(sway_bin, env, uid, require_cap_drop, has_caps, probe)
}

pub(crate) fn sway_launch_argv_with(
    sway_bin: &Path,
    env: &EnvMap,
    uid: u32,
    require_cap_drop: bool,
    check_caps: impl FnOnce(&Path, bool) -> Result<bool>,
    probe_runner: impl FnOnce(&[OsString], &EnvMap) -> Result<()>,
) -> Result<Vec<OsString>> {
    let real_sway = validate_trusted_executable_file(sway_bin, uid, "sway")?;
    if check_caps(&real_sway, require_cap_drop)? {
        let cap_drop_res: Result<Vec<OsString>> = (|| {
            let interp_raw = read_elf64_pt_interp(&real_sway)
                .with_context(|| format!("cannot read ELF64 PT_INTERP for {}", real_sway.display()))?;
            let real_interp = validate_trusted_executable_file(&interp_raw, uid, "ELF loader")?;
            let mut probe_env = EnvMap::new();
            for k in ["PATH", "LD_LIBRARY_PATH", "LANG", "LC_ALL"] {
                if let Some(v) = env.get(OsStr::new(k)) {
                    probe_env.insert(OsString::from(k), v.clone());
                }
            }
            if !probe_env.contains_key(OsStr::new("PATH")) {
                probe_env.insert("PATH".into(), "/usr/bin:/bin".into());
            }
            let probe_cmd = vec![
                real_interp.as_os_str().to_owned(),
                OsString::from("--argv0"),
                OsString::from("sway"),
                real_sway.as_os_str().to_owned(),
                OsString::from("--version"),
            ];
            probe_runner(&probe_cmd, &probe_env).map_err(|e| {
                if is_aborted(&e) {
                    e
                } else {
                    anyhow::anyhow!(
                        "loader {} lacks --argv0 required to drop caps on {} ({e:#})",
                        real_interp.display(),
                        real_sway.display()
                    )
                }
            })?;
            Ok(vec![
                real_interp.into_os_string(),
                OsString::from("--argv0"),
                OsString::from("sway"),
                real_sway.clone().into_os_string(),
                OsString::from("--unsupported-gpu"),
            ])
        })();
        match cap_drop_res {
            Ok(argv) => return Ok(argv),
            Err(e) if is_aborted(&e) || require_cap_drop => return Err(e),
            Err(e) => {
                diag(&format!(
                    "private desktop: keeping file capabilities on {} ({e:#})",
                    real_sway.display()
                ));
            }
        }
    }
    Ok(vec![real_sway.into_os_string(), OsString::from("--unsupported-gpu")])
}

pub fn query_sway(
    swaysock: &Path,
    opcode: u32,
    payload: &[u8],
    deadline: Instant,
    stop: &StopControl,
) -> Result<Value> {
    stop.check_live()?;
    let stream = connect_unix_interruptible(swaysock, deadline, Some(stop), "Sway IPC")?;
    let mut header = [0u8; 14];
    header[0..6].copy_from_slice(b"i3-ipc");
    header[6..10].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    header[10..14].copy_from_slice(&opcode.to_le_bytes());
    let mut req = Vec::with_capacity(14 + payload.len());
    req.extend_from_slice(&header);
    req.extend_from_slice(payload);
    sendall_bounded(stream.as_fd(), &req, deadline, Some(stop), "Sway IPC")?;
    let resp_hdr = recv_exact_bounded(stream.as_fd(), 14, deadline, Some(stop), "Sway IPC")?;
    let magic = &resp_hdr[0..6];
    let size = u32::from_le_bytes(resp_hdr[6..10].try_into().unwrap()) as usize;
    let reply = u32::from_le_bytes(resp_hdr[10..14].try_into().unwrap());
    ensure!(magic == b"i3-ipc" && reply == opcode && size <= MAX_SWAY_IPC_BYTES, "invalid Sway reply");
    let body = recv_exact_bounded(stream.as_fd(), size, deadline, Some(stop), "Sway IPC")?;
    serde_json::from_slice(&body).context("decode Sway IPC JSON")
}

pub fn check_geometry(
    swaysock: &Path,
    width: u32,
    height: u32,
    deadline: Instant,
    stop: &StopControl,
) -> Result<()> {
    let outputs = query_sway(swaysock, 3, &[], deadline, stop)?;
    let arr = outputs.as_array().filter(|a| a.len() == 1).context("unexpected private output geometry")?;
    let out = arr[0].as_object().context("unexpected private output geometry")?;
    let name_ok = out.get("name").and_then(Value::as_str) == Some("HEADLESS-1");
    let active_ok = out.get("active").and_then(Value::as_bool).unwrap_or(true);
    let rect_ok = out.get("rect") == Some(&json!({"x": 0, "y": 0, "width": width, "height": height}));
    let scale_ok = out.get("scale").and_then(Value::as_f64) == Some(1.0);
    let transform_ok = out.get("transform").and_then(Value::as_str) == Some("normal");
    ensure!(
        name_ok && active_ok && rect_ok && scale_ok && transform_ok,
        "unexpected private output geometry"
    );
    Ok(())
}

pub fn count_sway_windows(tree: &Value) -> Result<u32> {
    let root = tree.as_object().context("invalid Sway tree root")?;
    ensure!(
        root.get("type").and_then(Value::as_str) == Some("root")
            && root.get("nodes").is_some_and(Value::is_array),
        "invalid Sway tree root"
    );
    let mut stack: Vec<&Value> = vec![tree];
    let mut seen_ids: HashSet<i64> = HashSet::new();
    let mut count = 0u32;
    while let Some(node_val) = stack.pop() {
        let node = node_val.as_object().context("invalid Sway tree node")?;
        let ntype = node
            .get("type")
            .and_then(Value::as_str)
            .filter(|t| VALID_SWAY_NODE_TYPES.contains(t))
            .with_context(|| format!("invalid Sway node type: {:?}", node.get("type")))?;
        let nodes = match node.get("nodes") {
            None => &[][..],
            Some(v) => v.as_array().context("invalid Sway tree children")?.as_slice(),
        };
        let floating = match node.get("floating_nodes") {
            None => &[][..],
            Some(v) => v.as_array().context("invalid Sway tree children")?.as_slice(),
        };
        let nid = match node.get("id") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_i64().context("invalid Sway node field")?),
        };
        let pid = match node.get("pid") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let p = v.as_i64().context("invalid Sway node field")?;
                ensure!(p > 0, "invalid Sway node field");
                Some(p)
            }
        };
        let app_id = match node.get("app_id") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_str().context("invalid Sway node field")?),
        };
        let shell = match node.get("shell") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let s = v.as_str().filter(|s| !s.is_empty()).context("invalid Sway node field")?;
                Some(s)
            }
        };
        let wid = match node.get("window") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let w = v.as_i64().context("invalid Sway node field")?;
                ensure!(w > 0, "invalid Sway node field");
                Some(w)
            }
        };
        let has_client =
            pid.is_some() || app_id.is_some_and(|s| !s.is_empty()) || shell.is_some() || wid.is_some();
        if matches!(ntype, "con" | "floating_con") {
            if has_client {
                if nid.is_none_or(|id| seen_ids.insert(id)) {
                    count += 1;
                }
                continue;
            }
        } else if has_client {
            bail!("unexpected client indicator on Sway {ntype} node");
        }
        stack.extend(nodes.iter());
        stack.extend(floating.iter());
    }
    Ok(count)
}

pub fn focused_window(node: &Value) -> Option<Value> {
    let obj = node.as_object()?;
    if obj.get("focused").and_then(Value::as_bool) == Some(true) && obj.contains_key("pid") {
        return Some(json!({
            "id": obj.get("id").cloned().unwrap_or(Value::Null),
            "pid": obj.get("pid").cloned().unwrap_or(Value::Null),
            "app_id": obj.get("app_id").cloned().unwrap_or(Value::Null),
            "shell": obj.get("shell").cloned().unwrap_or(Value::Null),
            "title": obj.get("name").cloned().unwrap_or(Value::Null),
        }));
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for child in arr {
                if let Some(m) = focused_window(child) {
                    return Some(m);
                }
            }
        }
    }
    None
}

pub fn parse_chord(value: &str, x11: bool) -> Result<Vec<String>> {
    let parts: Vec<&str> = value.split('+').collect();
    ensure!(!parts.is_empty(), "empty key chord");
    let mut mods: Vec<&'static str> = Vec::new();
    for &raw_mod in &parts[..parts.len() - 1] {
        let lower = raw_mod.to_ascii_lowercase();
        let norm = match lower.as_str() {
            "shift" => "shift",
            "ctrl" | "control" => "ctrl",
            "logo" | "super" | "meta" => "logo",
            "alt" => "alt",
            "altgr" => "altgr",
            _ => bail!("invalid modifier"),
        };
        mods.push(norm);
    }
    let last = parts[parts.len() - 1];
    let lower_last = last.to_ascii_lowercase();
    let mapped = match lower_last.as_str() {
        "return" | "enter" => "Return",
        "backspace" => "BackSpace",
        "tab" => "Tab",
        "escape" | "esc" => "Escape",
        "delete" => "Delete",
        "home" => "Home",
        "end" => "End",
        "insert" => "Insert",
        "left" => "Left",
        "right" => "Right",
        "up" => "Up",
        "down" => "Down",
        "page_up" | "pageup" => "Page_Up",
        "page_down" | "pagedown" => "Page_Down",
        "space" => "space",
        "menu" => "Menu",
        "super" => "Super_L",
        "-" => "minus",
        "=" => "equal",
        "[" => "bracketleft",
        "]" => "bracketright",
        ";" => "semicolon",
        "'" => "apostrophe",
        "," => "comma",
        "." => "period",
        "/" => "slash",
        "`" => "grave",
        "\\" => "backslash",
        _ => last,
    };
    ensure!(
        !mapped.is_empty() && mapped.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "expected an XKB key name"
    );
    let final_name = if mapped.len() >= 2
        && matches!(mapped.as_bytes()[0], b'f' | b'F')
        && mapped.as_bytes()[1..].iter().all(|b| b.is_ascii_digit())
    {
        mapped.to_ascii_uppercase()
    } else {
        mapped.to_owned()
    };

    if x11 {
        let mut xparts: Vec<String> = mods
            .into_iter()
            .map(|m| match m {
                "logo" => "Super_L".to_owned(),
                "altgr" => "ISO_Level3_Shift".to_owned(),
                other => other.to_owned(),
            })
            .collect();
        xparts.push(final_name);
        Ok(vec![xparts.join("+")])
    } else {
        let mut args = Vec::with_capacity(mods.len() * 2 + 2);
        for m in mods {
            args.push("-M".to_owned());
            args.push(m.to_owned());
        }
        args.push("-k".to_owned());
        args.push(final_name);
        Ok(args)
    }
}

/// Ask Sway via i3-IPC `COMMAND` (opcode 0) to write its Xwayland `DISPLAY` into `<runtime>/display`.
pub fn xwayland_display(swaysock: &Path, runtime: &Path, stop: &StopControl) -> Result<String> {
    let path = runtime.join("display");
    let path_s = path.to_str().context("non-UTF-8 display probe path")?;
    let cmd = format!("exec printenv DISPLAY > '{path_s}'");
    let deadline = Instant::now() + Duration::from_secs(5);
    let _ = query_sway(swaysock, 0, cmd.as_bytes(), deadline, stop)?;
    while Instant::now() < deadline {
        stop.check_live()?;
        if let Ok(raw) = fs::read_to_string(&path) {
            let trimmed = raw.trim();
            if is_valid_display(trimmed) {
                return Ok(trimmed.to_owned());
            }
        }
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(20))
            .max(Duration::from_millis(5));
        stop.wait_interruptible(wait)?;
    }
    stop.check_live()?;
    bail!("private Sway did not provide an Xwayland display")
}

/// Capture the private Sway output in-process via `zwlr_screencopy_manager_v1` and encode PNG.
pub fn capture_png(
    wayland_display: &Path,
    width: u32,
    height: u32,
    cursor: bool,
    max_bytes: usize,
    deadline: Instant,
    stop: Option<&StopControl>,
) -> Result<Vec<u8>> {
    let t0 = Instant::now();
    let stream = connect_unix_interruptible(wayland_display, deadline, stop, "Wayland screencopy")?;
    let rect = Rect { x: 0, y: 0, width, height };
    let frame = match stop {
        Some(sc) => {
            let stop_fds = sc.poll_stop_fds();
            capture_with_stop(stream, rect, cursor, deadline, &stop_fds, &|| sc.is_stopping())?
        }
        None => capture_with_stop(stream, rect, cursor, deadline, &[], &|| false)?,
    };
    frame.into_png(t0, max_bytes)
}
