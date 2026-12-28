use std::collections::HashSet;
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use rustix::fs::{
    chmodat, fchmod, flock, fstat, mkdirat, open, openat, statat, unlinkat, AtFlags, FileType,
    FlockOperation, Mode, OFlags,
};
use rustix::net::{bind, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

pub const MAX_UNIX_PATH: usize = 107;
/// Exact XDG base length limit: `107 - len("/cua-<16hex>/sway-ipc.4294967295.4194304.sock")` == 53.
pub const MAX_XDG_RUNTIME_BASE: usize =
    MAX_UNIX_PATH - "/cua-0000000000000000/sway-ipc.4294967295.4194304.sock".len();

const SYSTEM_TOP_DIRS: &[&str] = &["usr", "lib", "lib64", "bin", "sbin", "opt", "etc"];

pub fn diag(msg: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{msg}");
}

pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

pub fn is_safe_path_str(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-'))
}

pub fn is_system_install_path(path: &Path) -> bool {
    let mut comps = path.components();
    matches!(comps.next(), Some(Component::RootDir))
        && matches!(
            comps.next(),
            Some(Component::Normal(first)) if first.to_str().is_some_and(|s| SYSTEM_TOP_DIRS.contains(&s))
        )
}

pub fn check_clean_utf8(path: &Path, label: &str) -> Result<String> {
    let text = path.to_str().with_context(|| format!("{label} path is not valid UTF-8"))?;
    ensure!(!text.is_empty(), "{label} path cannot be empty");
    ensure!(!text.chars().any(char::is_control), "{label} path contains control characters");
    Ok(text.to_owned())
}

pub fn check_unix_path(path: &Path) -> Result<Vec<u8>> {
    let raw = path.as_os_str().as_bytes();
    ensure!(
        !raw.contains(&0) && !raw.is_empty() && raw.len() <= MAX_UNIX_PATH,
        "Unix socket path exceeds {MAX_UNIX_PATH} bytes: {}",
        path.display()
    );
    Ok(raw.to_vec())
}

pub fn normalize_no_resolve(raw_path: &Path) -> Result<PathBuf> {
    let bytes = raw_path.as_os_str().as_bytes();
    ensure!(!bytes.is_empty() && !bytes.contains(&0), "invalid empty or NUL path");
    for comp in raw_path.components() {
        ensure!(
            !matches!(comp, Component::ParentDir),
            "dot-dot traversal refused in path: {}",
            raw_path.display()
        );
    }
    let abs = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        std::env::current_dir().context("resolve current directory")?.join(raw_path)
    };
    let mut out = PathBuf::from("/");
    for comp in abs.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(p) => out.push(p),
            Component::ParentDir => bail!("dot-dot traversal refused in path: {}", raw_path.display()),
            Component::Prefix(_) => bail!("unsupported path prefix: {}", raw_path.display()),
        }
    }
    Ok(out)
}

pub fn set_cloexec(fd: BorrowedFd<'_>, cloexec: bool) -> Result<()> {
    use rustix::io::{fcntl_getfd, fcntl_setfd, FdFlags};
    let mut flags = fcntl_getfd(fd).map_err(std::io::Error::from)?;
    if cloexec {
        flags |= FdFlags::CLOEXEC;
    } else {
        flags.remove(FdFlags::CLOEXEC);
    }
    fcntl_setfd(fd, flags).map_err(std::io::Error::from)?;
    Ok(())
}

pub fn set_nonblocking(fd: BorrowedFd<'_>, nb: bool) -> Result<()> {
    use rustix::fs::{fcntl_getfl, fcntl_setfl};
    let mut flags = fcntl_getfl(fd).map_err(std::io::Error::from)?;
    if nb {
        flags |= OFlags::NONBLOCK;
    } else {
        flags.remove(OFlags::NONBLOCK);
    }
    fcntl_setfl(fd, flags).map_err(std::io::Error::from)?;
    Ok(())
}

pub fn peer_cred(fd: BorrowedFd<'_>) -> Result<(i32, u32, u32)> {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("SO_PEERCRED failed");
    }
    ensure!(len as usize >= std::mem::size_of::<libc::ucred>(), "short SO_PEERCRED reply");
    Ok((cred.pid, cred.uid, cred.gid))
}

pub fn random_hex(nbytes: usize) -> Result<String> {
    let mut buf = vec![0u8; nbytes];
    let mut filled = 0;
    while filled < nbytes {
        let got = rustix::rand::getrandom(&mut buf[filled..], rustix::rand::GetRandomFlags::empty())
            .map_err(std::io::Error::from)
            .context("getrandom failed")?;
        filled += got;
    }
    let mut out = String::with_capacity(nbytes * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in buf {
        out.push(char::from(HEX[(b >> 4) as usize]));
        out.push(char::from(HEX[(b & 0x0f) as usize]));
    }
    Ok(out)
}

/// Walk `path` from `/` using `openat(..., O_PATH | O_NOFOLLOW | O_CLOEXEC)` without following symlinks.
pub fn validate_ancestors(
    path: &Path,
    uid: u32,
    allow_missing_leaf: bool,
    check_leaf_perms: bool,
    non_writable_leaf: bool,
) -> Result<()> {
    ensure!(path.is_absolute(), "expected an absolute path: {}", path.display());
    for comp in path.components() {
        ensure!(
            !matches!(comp, Component::ParentDir),
            "dot-dot traversal refused in path: {}",
            path.display()
        );
    }
    let mut cur_fd = open("/", OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
        .map_err(std::io::Error::from)
        .context("open filesystem root")?;
    let rst = fstat(&cur_fd).map_err(std::io::Error::from)?;
    let rmode = rst.st_mode;
    ensure!(
        FileType::from_raw_mode(rmode) == FileType::Directory
            && (rst.st_uid == 0 || rst.st_uid == uid)
            && ((rmode & 0o022) == 0 || (rmode & 0o1000) != 0),
        "untrusted or writable non-sticky filesystem root"
    );

    let comps: Vec<&OsStr> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p),
            _ => None,
        })
        .collect();
    let mut cur_path = PathBuf::from("/");
    for (idx, part) in comps.iter().enumerate() {
        cur_path.push(part);
        let is_leaf = idx + 1 == comps.len();
        let next_fd =
            match openat(&cur_fd, *part, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::NOENT) if is_leaf && allow_missing_leaf => return Ok(()),
                Err(e) => {
                    return Err(std::io::Error::from(e))
                        .with_context(|| format!("inspect path component {}", cur_path.display()));
                }
            };
        let st = fstat(&next_fd).map_err(std::io::Error::from)?;
        let ftype = FileType::from_raw_mode(st.st_mode);
        ensure!(ftype != FileType::Symlink, "symlink component refused in path: {}", cur_path.display());
        if ftype != FileType::Directory {
            if is_leaf {
                bail!("expected a directory at {}", cur_path.display());
            } else {
                bail!("non-directory ancestor: {}", cur_path.display());
            }
        }
        if !is_leaf || check_leaf_perms || non_writable_leaf {
            ensure!(st.st_uid == 0 || st.st_uid == uid, "untrusted owner on {}", cur_path.display());
            if is_leaf && non_writable_leaf {
                ensure!((st.st_mode & 0o022) == 0, "writable directory refused: {}", cur_path.display());
            } else {
                ensure!(
                    (st.st_mode & 0o022) == 0 || (st.st_mode & 0o1000) != 0,
                    "writable non-sticky ancestor refused: {}",
                    cur_path.display()
                );
            }
        }
        cur_fd = next_fd;
    }
    Ok(())
}

fn open_parent_dir_nofollow(parent: &Path) -> Result<OwnedFd> {
    let fd =
        open(parent, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
            .map_err(std::io::Error::from)
            .with_context(|| format!("open parent directory {}", parent.display()))?;
    Ok(fd)
}

fn open_child_dir_for_rmtree(
    dir_fd: BorrowedFd<'_>,
    name: &OsStr,
    expected_id: (u64, u64),
) -> Result<Option<OwnedFd>> {
    match openat(
        dir_fd,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(cfd) => Ok(Some(cfd)),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(rustix::io::Errno::ACCESS) => {
            // Unprivileged owner with a guest-created mode-000 subdir: pin via O_PATH,
            // verify ownership and (dev, ino), restore 0700 via pinned handle, then reopen.
            let pin = match openat(
                dir_fd,
                name,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(e) => return Err(std::io::Error::from(e).into()),
            };
            let pst = fstat(&pin).map_err(std::io::Error::from)?;
            let uid = current_uid();
            ensure!(
                FileType::from_raw_mode(pst.st_mode) == FileType::Directory
                    && pst.st_uid == uid
                    && (pst.st_dev as u64, pst.st_ino as u64) == expected_id,
                "child directory identity mismatch while restoring permissions"
            );
            let proc_fd = CString::new(format!("/proc/self/fd/{}", pin.as_raw_fd())).unwrap();
            let rc = unsafe { libc::chmod(proc_fd.as_ptr(), 0o700) };
            if rc != 0 {
                let st_again =
                    statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
                ensure!(
                    FileType::from_raw_mode(st_again.st_mode) == FileType::Directory
                        && st_again.st_uid == uid
                        && (st_again.st_dev as u64, st_again.st_ino as u64) == expected_id,
                    "child directory replaced before chmod fallback"
                );
                chmodat(dir_fd, name, Mode::from_raw_mode(0o700), AtFlags::empty())
                    .map_err(std::io::Error::from)?;
            }
            let cfd = match openat(
                dir_fd,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(e) => return Err(std::io::Error::from(e).into()),
            };
            let cst = fstat(&cfd).map_err(std::io::Error::from)?;
            ensure!(
                FileType::from_raw_mode(cst.st_mode) == FileType::Directory
                    && cst.st_uid == uid
                    && (cst.st_dev as u64, cst.st_ino as u64) == expected_id,
                "child directory replaced during reopen"
            );
            Ok(Some(cfd))
        }
        Err(e) => Err(std::io::Error::from(e).into()),
    }
}

fn rmtree_fd(dir_fd: BorrowedFd<'_>) -> Result<()> {
    let _ = fchmod(dir_fd, Mode::from_raw_mode(0o700));
    let dup_fd = rustix::io::fcntl_dupfd_cloexec(dir_fd, 0).map_err(std::io::Error::from)?;
    let mut dir = rustix::fs::Dir::read_from(&dup_fd).map_err(std::io::Error::from)?;
    let mut names = Vec::new();
    while let Some(entry) = dir.next() {
        let entry = entry.map_err(std::io::Error::from)?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        names.push(OsString::from_vec(name.to_vec()));
    }
    drop(dir);
    drop(dup_fd);

    let mut first_err: Option<anyhow::Error> = None;
    for name in names {
        let res: Result<()> = (|| {
            let st = match statat(dir_fd, &name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(s) => s,
                Err(rustix::io::Errno::NOENT) => return Ok(()),
                Err(e) => return Err(std::io::Error::from(e).into()),
            };
            if FileType::from_raw_mode(st.st_mode) == FileType::Directory {
                if let Some(cfd) =
                    open_child_dir_for_rmtree(dir_fd, &name, (st.st_dev as u64, st.st_ino as u64))?
                {
                    let sub_res = rmtree_fd(cfd.as_fd());
                    drop(cfd);
                    sub_res?;
                    match unlinkat(dir_fd, &name, AtFlags::REMOVEDIR) {
                        Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                        Err(e) => return Err(std::io::Error::from(e).into()),
                    }
                }
            } else {
                match unlinkat(dir_fd, &name, AtFlags::empty()) {
                    Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                    Err(e) => return Err(std::io::Error::from(e).into()),
                }
            }
            Ok(())
        })();
        if let Err(err) = res {
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

fn rmdir_if_same_leaf(path: &Path, dev: u64, ino: u64, label: &str) -> Result<bool> {
    let uid = current_uid();
    match validate_ancestors(path, uid, true, false, false) {
        Ok(()) => {}
        Err(err) => {
            if let Some(ioe) = err.downcast_ref::<std::io::Error>() {
                if matches!(ioe.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) {
                    return Ok(true);
                }
                return Err(err);
            }
            diag(&format!(
                "private desktop: leaving replaced {label} ancestor untouched: {}",
                path.display()
            ));
            return Ok(false);
        }
    }
    let Some(parent) = path.parent() else {
        return Ok(false);
    };
    let Some(leaf) = path.file_name() else {
        return Ok(false);
    };
    let pfd = match open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(true),
        Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
            diag(&format!("private desktop: leaving replaced {label} parent untouched: {}", path.display()));
            return Ok(false);
        }
        Err(e) => return Err(std::io::Error::from(e).into()),
    };
    let st = match statat(&pfd, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(s) => s,
        Err(rustix::io::Errno::NOENT) => return Ok(true),
        Err(e) => return Err(std::io::Error::from(e).into()),
    };
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory
        || (st.st_dev as u64, st.st_ino as u64) != (dev, ino)
    {
        diag(&format!("private desktop: leaving replaced {label} untouched: {}", path.display()));
        return Ok(false);
    }
    match unlinkat(&pfd, leaf, AtFlags::REMOVEDIR) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(true),
        Err(rustix::io::Errno::NOTEMPTY | rustix::io::Errno::EXIST) => {
            diag(&format!("private desktop: leaving non-empty {label} untouched: {}", path.display()));
            Ok(false)
        }
        Err(e) => Err(std::io::Error::from(e).into()),
    }
}

pub struct OwnedDir {
    pub path: PathBuf,
    pub fd: Option<OwnedFd>,
    pub dev: u64,
    pub ino: u64,
    pub created: bool,
    pub locked: bool,
}

impl OwnedDir {
    pub fn as_fd(&self) -> Option<BorrowedFd<'_>> {
        self.fd.as_ref().map(AsFd::as_fd)
    }

    pub fn matches_path(&self) -> Result<bool> {
        match fs::symlink_metadata(&self.path) {
            Ok(meta) => Ok(meta.is_dir() && (meta.dev(), meta.ino()) == (self.dev, self.ino)),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub fn close(&mut self) {
        self.fd = None;
    }

    pub fn remove_tree_if_same(&mut self) -> Result<bool> {
        let res = (|| {
            let Some(fd) = self.fd.as_ref() else {
                return Ok(true);
            };
            let meta = match fs::symlink_metadata(&self.path) {
                Ok(m) => m,
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => {
                    return Ok(true);
                }
                Err(e) => return Err(e.into()),
            };
            if !meta.is_dir() || (meta.dev(), meta.ino()) != (self.dev, self.ino) {
                diag(&format!(
                    "private desktop: leaving replaced runtime path untouched: {}",
                    self.path.display()
                ));
                return Ok(false);
            }
            rmtree_fd(fd.as_fd())?;
            rmdir_if_same_leaf(&self.path, self.dev, self.ino, "runtime path")
        })();
        self.close();
        res
    }

    pub fn remove_empty_if_created(&mut self) -> Result<bool> {
        let res = if self.created && self.locked && self.fd.is_some() {
            rmdir_if_same_leaf(&self.path, self.dev, self.ino, "session directory")
        } else {
            Ok(true)
        };
        self.close();
        res
    }
}

fn open_locked_child(
    parent_fd: BorrowedFd<'_>,
    leaf: &OsStr,
    full_path: PathBuf,
    uid: u32,
    created: bool,
    lock: bool,
    enforce_mode_0700: bool,
) -> Result<OwnedDir> {
    let mut created_id: Option<(u64, u64)> = None;
    let mut lock_contended = false;
    let res: Result<OwnedDir> = (|| {
        if created {
            let cst = statat(parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
            if FileType::from_raw_mode(cst.st_mode) == FileType::Directory && cst.st_uid == uid {
                created_id = Some((cst.st_dev as u64, cst.st_ino as u64));
            }
        }
        let fd = openat(
            parent_fd,
            leaf,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)
        .with_context(|| format!("cannot open session directory {}", full_path.display()))?;
        let mut st = fstat(&fd).map_err(std::io::Error::from)?;
        ensure!(
            FileType::from_raw_mode(st.st_mode) == FileType::Directory
                && st.st_uid == uid
                && (enforce_mode_0700 || (st.st_mode & 0o077) == 0),
            "session directory must be owned by you with mode 0700"
        );
        if created {
            ensure!(
                created_id == Some((st.st_dev as u64, st.st_ino as u64)),
                "session directory changed during open"
            );
        }
        let mut have_lock = false;
        if lock {
            match flock(&fd, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => have_lock = true,
                Err(rustix::io::Errno::WOULDBLOCK | rustix::io::Errno::ACCESS) => {
                    lock_contended = true;
                    bail!("session directory already in use: {}", full_path.display());
                }
                Err(e) => return Err(std::io::Error::from(e).into()),
            }
        }
        if enforce_mode_0700 {
            fchmod(&fd, Mode::from_raw_mode(0o700)).map_err(std::io::Error::from)?;
            st = fstat(&fd).map_err(std::io::Error::from)?;
            ensure!((st.st_mode & 0o077) == 0, "directory mode not 0700: {}", full_path.display());
        }
        let lst = statat(parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
        ensure!((lst.st_dev, lst.st_ino) == (st.st_dev, st.st_ino), "session directory changed during open");
        Ok(OwnedDir {
            path: full_path,
            fd: Some(fd),
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
            created: created && have_lock,
            locked: have_lock,
        })
    })();

    if res.is_err() && created && !lock_contended {
        if let Some(cid) = created_id {
            if let Ok(cur) = statat(parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW) {
                if FileType::from_raw_mode(cur.st_mode) == FileType::Directory
                    && cur.st_uid == uid
                    && (cur.st_dev as u64, cur.st_ino as u64) == cid
                {
                    let _ = unlinkat(parent_fd, leaf, AtFlags::REMOVEDIR);
                }
            }
        }
    }
    res
}

pub fn open_session_dir(raw_path: &Path, create: bool, lock: bool, check_sockets: bool) -> Result<OwnedDir> {
    ensure!(!(create && !lock), "create=true requires lock=true");
    let uid = current_uid();
    if create || lock {
        rustix::process::umask(Mode::from_raw_mode(0o077));
    }
    let path = normalize_no_resolve(raw_path)?;
    ensure!(path != Path::new("/"), "session directory cannot be filesystem root");
    if check_sockets {
        check_unix_path(&path.join("control.sock"))?;
        check_unix_path(&path.join("preview.sock"))?;
    }
    validate_ancestors(&path, uid, create, false, false)?;
    let parent = path.parent().context("missing parent directory")?;
    let leaf = path.file_name().context("missing directory leaf")?.to_os_string();
    let parent_fd = open_parent_dir_nofollow(parent)?;
    let mut created = false;
    if create {
        match mkdirat(&parent_fd, &leaf, Mode::from_raw_mode(0o700)) {
            Ok(()) => created = true,
            Err(rustix::io::Errno::EXIST) => {}
            Err(e) => return Err(std::io::Error::from(e).into()),
        }
    }
    open_locked_child(parent_fd.as_fd(), &leaf, path, uid, created, lock, false)
}

fn allocate_locked_dir(base: &Path, prefix: &str, check_sockets: bool) -> Result<OwnedDir> {
    let uid = current_uid();
    rustix::process::umask(Mode::from_raw_mode(0o077));
    validate_ancestors(base, uid, false, true, false)?;
    let base_fd =
        open(base, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
            .map_err(std::io::Error::from)
            .with_context(|| format!("open allocation base {}", base.display()))?;
    let bst = fstat(&base_fd).map_err(std::io::Error::from)?;
    ensure!(
        FileType::from_raw_mode(bst.st_mode) == FileType::Directory
            && (bst.st_uid == 0 || bst.st_uid == uid)
            && ((bst.st_mode & 0o022) == 0 || (bst.st_mode & 0o1000) != 0),
        "untrusted or writable non-sticky allocation base: {}",
        base.display()
    );
    for _ in 0..32 {
        let leaf = format!("{prefix}{}", random_hex(8)?);
        let cand = base.join(&leaf);
        let cand_s =
            cand.to_str().with_context(|| format!("non-UTF-8 generated path: {}", cand.display()))?;
        ensure!(
            is_safe_path_str(cand_s) && !cand.components().any(|c| matches!(c, Component::ParentDir)),
            "unsafe generated path: {}",
            cand.display()
        );
        if check_sockets {
            check_unix_path(&cand.join("control.sock"))?;
            check_unix_path(&cand.join("preview.sock"))?;
        }
        match mkdirat(&base_fd, &leaf, Mode::from_raw_mode(0o700)) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => continue,
            Err(e) => return Err(std::io::Error::from(e).into()),
        }
        return open_locked_child(base_fd.as_fd(), OsStr::new(&leaf), cand, uid, true, true, true);
    }
    bail!("unable to allocate unique directory under {}", base.display())
}

pub(crate) fn usable_xdg_runtime_base_from(raw_xdg: Option<&OsStr>) -> Option<PathBuf> {
    let raw = raw_xdg?;
    let uid = current_uid();
    let res: Result<PathBuf> = (|| {
        let text = raw.to_str().context("non-UTF-8 XDG_RUNTIME_DIR")?;
        let base = PathBuf::from(text);
        ensure!(
            !text.contains('\0')
                && !base.components().any(|c| matches!(c, Component::ParentDir))
                && base.is_absolute()
                && is_safe_path_str(text),
            "unsafe or relative path"
        );
        ensure!(text.len() <= MAX_XDG_RUNTIME_BASE, "path too long for private Wayland/Sway sockets");
        validate_ancestors(&base, uid, false, true, false)?;
        let st = fs::symlink_metadata(&base)?;
        ensure!(
            st.is_dir() && st.uid() == uid && (st.mode() & 0o077) == 0,
            "must be mode 0700 owned by current UID"
        );
        Ok(base)
    })();
    match res {
        Ok(b) => Some(b),
        Err(reason) => {
            diag(&format!("private desktop: ignoring XDG_RUNTIME_DIR ({reason}); falling back to /tmp"));
            None
        }
    }
}

pub fn allocate_lazy_session_dir() -> Result<OwnedDir> {
    allocate_lazy_session_dir_with_xdg(std::env::var_os("XDG_RUNTIME_DIR").as_deref())
}

pub(crate) fn allocate_lazy_session_dir_with_xdg(raw_xdg: Option<&OsStr>) -> Result<OwnedDir> {
    let mut bases = Vec::new();
    if let Some(xdg) = usable_xdg_runtime_base_from(raw_xdg) {
        let sample = xdg.join("cua-s-0000000000000000");
        if check_unix_path(&sample.join("control.sock")).is_ok()
            && check_unix_path(&sample.join("preview.sock")).is_ok()
        {
            bases.push(xdg);
        }
    }
    bases.push(PathBuf::from("/tmp"));
    let mut last_err = None;
    for base in bases {
        match allocate_locked_dir(&base, "cua-s-", true) {
            Ok(d) => return Ok(d),
            Err(e) => last_err = Some(e),
        }
    }
    bail!(
        "unable to allocate lazy private session directory: {}",
        last_err.map(|e| format!("{e:#}")).unwrap_or_default()
    )
}

pub fn allocate_runtime_and_home() -> Result<(OwnedDir, OwnedDir)> {
    allocate_runtime_and_home_with_xdg(std::env::var_os("XDG_RUNTIME_DIR").as_deref())
}

pub(crate) fn allocate_runtime_and_home_with_xdg(raw_xdg: Option<&OsStr>) -> Result<(OwnedDir, OwnedDir)> {
    let mut runtime = None;
    if let Some(xdg) = usable_xdg_runtime_base_from(raw_xdg) {
        match allocate_locked_dir(&xdg, "cua-", false) {
            Ok(rt) => runtime = Some(rt),
            Err(reason) => {
                diag(&format!("private desktop: XDG_RUNTIME_DIR unusable ({reason}); falling back to /tmp"));
            }
        }
    }
    let mut runtime = match runtime {
        Some(rt) => rt,
        None => allocate_locked_dir(Path::new("/tmp"), "cua-rt-", false)?,
    };
    let res = (|| {
        check_unix_path(&runtime.path.join("sway-ipc.4294967295.4194304.sock"))?;
        allocate_locked_dir(Path::new("/tmp"), "cua-home-", false)
    })();
    match res {
        Ok(home) => Ok((runtime, home)),
        Err(e) => {
            let _ = runtime.remove_tree_if_same();
            Err(e)
        }
    }
}

pub struct PinnedSocket {
    pub dir_path: PathBuf,
    pub name: String,
    pub path: PathBuf,
    dir_fd: Option<OwnedFd>,
    dir_dev: u64,
    dir_ino: u64,
    pin_fd: Option<OwnedFd>,
    pub dev: u64,
    pub ino: u64,
    pub uid: u32,
}

impl PinnedSocket {
    pub fn matches(&self) -> bool {
        let Some(dir_fd) = self.dir_fd.as_ref() else {
            return false;
        };
        let Ok(dmeta) = fs::symlink_metadata(&self.dir_path) else {
            return false;
        };
        if !dmeta.is_dir() || (dmeta.dev(), dmeta.ino()) != (self.dir_dev, self.dir_ino) {
            return false;
        }
        let Ok(cur) = statat(dir_fd, &self.name, AtFlags::SYMLINK_NOFOLLOW) else {
            return false;
        };
        FileType::from_raw_mode(cur.st_mode) == FileType::Socket
            && cur.st_uid == self.uid
            && (cur.st_dev as u64, cur.st_ino as u64) == (self.dev, self.ino)
    }

    pub fn require_match(&self, label: &str) -> Result<()> {
        ensure!(self.matches(), "{label}");
        Ok(())
    }

    pub fn close(&mut self) {
        self.pin_fd = None;
        self.dir_fd = None;
    }

    pub fn unlink_if_same(&mut self) -> Result<bool> {
        let res = (|| {
            let Some(dir_fd) = self.dir_fd.as_ref() else {
                return Ok(true);
            };
            let cur = match statat(dir_fd, &self.name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(c) => c,
                Err(rustix::io::Errno::NOENT) => return Ok(true),
                Err(e) => return Err(std::io::Error::from(e).into()),
            };
            if (cur.st_dev as u64, cur.st_ino as u64) == (self.dev, self.ino) {
                match unlinkat(dir_fd, &self.name, AtFlags::empty()) {
                    Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(true),
                    Err(e) => Err(std::io::Error::from(e).into()),
                }
            } else {
                diag(&format!("private desktop: leaving replaced socket untouched: {}", self.path.display()));
                Ok(false)
            }
        })();
        self.close();
        res
    }

    pub fn connect(&self, timeout: Duration) -> Result<(UnixStream, i32)> {
        check_unix_path(&self.path)?;
        self.require_match("private session replaced")?;
        let deadline = std::time::Instant::now() + timeout;
        let stream = kmscua::connect_unix_until(&self.path, deadline)
            .with_context(|| format!("connect to {}", self.path.display()))?;
        let (peer_pid, peer_uid, _) = peer_cred(stream.as_fd())?;
        ensure!(peer_uid == self.uid, "private socket peer UID mismatch");
        self.require_match("private session replaced")?;
        Ok((stream, peer_pid))
    }
}

fn open_dir_opath_pin(owner_dir: &OwnedDir) -> Result<OwnedFd> {
    let dir_fd = owner_dir.as_fd().context("owner directory is closed")?;
    let pin = openat(
        dir_fd,
        ".",
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    let st = fstat(&pin).map_err(std::io::Error::from)?;
    ensure!(
        (st.st_dev as u64, st.st_ino as u64) == (owner_dir.dev, owner_dir.ino),
        "owner directory identity mismatch"
    );
    Ok(pin)
}

fn chmod_pinned_socket_0600(dir_fd: BorrowedFd<'_>, name: &str, pin_fd: BorrowedFd<'_>) -> Result<()> {
    let proc_fd_path = format!("/proc/self/fd/{}", pin_fd.as_raw_fd());
    let cpath = CString::new(proc_fd_path).unwrap();
    let rc = unsafe { libc::chmod(cpath.as_ptr(), 0o600) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == ErrorKind::NotFound {
        chmodat(dir_fd, name, Mode::from_raw_mode(0o600), AtFlags::empty()).map_err(std::io::Error::from)?;
        return Ok(());
    }
    Err(err.into())
}

/// Bind a raw Unix socket WITHOUT calling `listen()`, pin its filesystem entry with
/// `O_PATH | O_NOFOLLOW | O_CLOEXEC`, enforce mode `0600`, and verify ownership/inode.
pub fn bind_pinned_socket(
    owner_dir: &OwnedDir,
    name: &str,
    sock_type: SocketType,
) -> Result<(OwnedFd, PinnedSocket)> {
    let uid = current_uid();
    let dir_fd = owner_dir.as_fd().context("owner directory is closed")?;
    let full_path = owner_dir.path.join(name);
    check_unix_path(&full_path)?;
    match statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => {}
        Ok(_) => {
            bail!("refusing existing entry at {}; choose a fresh session directory", full_path.display())
        }
        Err(e) => return Err(std::io::Error::from(e).into()),
    }

    let sock = socket_with(AddressFamily::UNIX, sock_type, SocketFlags::CLOEXEC, None)
        .map_err(std::io::Error::from)
        .context("create Unix socket")?;
    let addr = SocketAddrUnix::new(&full_path)
        .map_err(|e| anyhow!("invalid Unix socket path {}: {e}", full_path.display()))?;
    match bind(&sock, &addr) {
        Ok(()) => {}
        Err(rustix::io::Errno::ADDRINUSE) => {
            bail!("refusing existing entry at {}; choose a fresh session directory", full_path.display());
        }
        Err(e) => {
            return Err(std::io::Error::from(e))
                .with_context(|| format!("bind Unix socket {}", full_path.display()));
        }
    }

    let mut bound_id: Option<(u64, u64)> = None;
    let pin_res: Result<PinnedSocket> = (|| {
        // Record the newly bound socket's no-follow identity immediately using 0 extra FDs,
        // so an EMFILE on O_PATH pinning still unlinks the owned socket cleanly.
        let bst = statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
        ensure!(
            FileType::from_raw_mode(bst.st_mode) == FileType::Socket && bst.st_uid == uid,
            "bound entry is not an owned Unix socket: {}",
            full_path.display()
        );
        let id = (bst.st_dev as u64, bst.st_ino as u64);
        bound_id = Some(id);
        let pin_fd = openat(dir_fd, name, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
            .map_err(std::io::Error::from)?;
        let st = fstat(&pin_fd).map_err(std::io::Error::from)?;
        ensure!(
            FileType::from_raw_mode(st.st_mode) == FileType::Socket
                && st.st_uid == uid
                && (st.st_dev as u64, st.st_ino as u64) == id,
            "bound socket replaced before pin: {}",
            full_path.display()
        );
        chmod_pinned_socket_0600(dir_fd, name, pin_fd.as_fd())?;
        let cur = statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
        ensure!(
            FileType::from_raw_mode(cur.st_mode) == FileType::Socket
                && cur.st_uid == uid
                && (cur.st_dev as u64, cur.st_ino as u64) == id,
            "bound socket replaced during chmod: {}",
            full_path.display()
        );
        let dir_pin = open_dir_opath_pin(owner_dir)?;
        Ok(PinnedSocket {
            dir_path: owner_dir.path.clone(),
            name: name.to_owned(),
            path: full_path.clone(),
            dir_fd: Some(dir_pin),
            dir_dev: owner_dir.dev,
            dir_ino: owner_dir.ino,
            pin_fd: Some(pin_fd),
            dev: id.0,
            ino: id.1,
            uid,
        })
    })();

    if pin_res.is_err() {
        if let Some(id) = bound_id {
            if let Ok(cur) = statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                if FileType::from_raw_mode(cur.st_mode) == FileType::Socket
                    && cur.st_uid == uid
                    && (cur.st_dev as u64, cur.st_ino as u64) == id
                {
                    let _ = unlinkat(dir_fd, name, AtFlags::empty());
                }
            }
        }
    }
    Ok((sock, pin_res?))
}

pub fn open_pinned_socket(owner_dir: &OwnedDir, name: &str) -> Result<PinnedSocket> {
    let uid = current_uid();
    let dir_fd = owner_dir.as_fd().context("owner directory is closed")?;
    let full_path = owner_dir.path.join(name);
    check_unix_path(&full_path)?;
    let pin_fd = openat(dir_fd, name, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
        .map_err(std::io::Error::from)
        .with_context(|| format!("open pinned socket {}", full_path.display()))?;
    let st = fstat(&pin_fd).map_err(std::io::Error::from)?;
    ensure!(
        FileType::from_raw_mode(st.st_mode) == FileType::Socket && st.st_uid == uid,
        "expected your own Unix socket at {}",
        full_path.display()
    );
    let dir_pin = open_dir_opath_pin(owner_dir)?;
    Ok(PinnedSocket {
        dir_path: owner_dir.path.clone(),
        name: name.to_owned(),
        path: full_path,
        dir_fd: Some(dir_pin),
        dir_dev: owner_dir.dev,
        dir_ino: owner_dir.ino,
        pin_fd: Some(pin_fd),
        dev: st.st_dev as u64,
        ino: st.st_ino as u64,
        uid,
    })
}

fn check_owner_uid(file_uid: u32, path: &Path, my_uid: u32, require_root: bool) -> Result<()> {
    let ok = if require_root { file_uid == 0 } else { file_uid == 0 || file_uid == my_uid };
    ensure!(ok, "untrusted ownership (uid {file_uid}) on {}", path.display());
    Ok(())
}

pub fn validate_trusted_executable_file(raw_path: &Path, uid: u32, label: &str) -> Result<PathBuf> {
    let real =
        fs::canonicalize(raw_path).with_context(|| format!("canonicalize {label} {}", raw_path.display()))?;
    let _ = check_clean_utf8(&real, label)?;
    if let Some(parent) = real.parent().filter(|p| *p != Path::new("/")) {
        validate_ancestors(parent, uid, false, false, true)?;
    }
    let st = fs::symlink_metadata(&real).with_context(|| format!("inspect {label} {}", real.display()))?;
    let req_root = is_system_install_path(&real);
    ensure!(
        !st.file_type().is_symlink() && st.is_file(),
        "expected regular file for {label}: {}",
        real.display()
    );
    check_owner_uid(st.uid(), &real, uid, req_root)?;
    ensure!(
        (st.mode() & 0o022) == 0 && (st.mode() & 0o111) != 0,
        "unsafe or non-executable mode on {label}: {}",
        real.display()
    );
    Ok(real)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedExe {
    pub canonical_path: PathBuf,
    pub canonical_str: String,
    pub dev: u64,
    pub ino: u64,
}

impl VerifiedExe {
    pub fn verify_current() -> Result<Self> {
        let uid = current_uid();
        let link = fs::read_link("/proc/self/exe").context("readlink /proc/self/exe")?;
        if link.to_string_lossy().ends_with(" (deleted)") {
            bail!("cua executable was deleted or replaced on disk ({}); restart cua", link.display());
        }
        let proc_meta = fs::metadata("/proc/self/exe").context("stat /proc/self/exe")?;
        let raw_exe = std::env::current_exe().context("locate current cua executable")?;
        let canonical_path = validate_trusted_executable_file(&raw_exe, uid, "cua")?;
        let canonical_str = check_clean_utf8(&canonical_path, "cua")?;
        let path_meta = fs::symlink_metadata(&canonical_path)
            .with_context(|| format!("lstat {}", canonical_path.display()))?;
        ensure!(
            (path_meta.dev(), path_meta.ino()) == (proc_meta.dev(), proc_meta.ino()),
            "cua executable at {} was replaced on disk since launch; restart cua",
            canonical_path.display()
        );
        Ok(Self { canonical_path, canonical_str, dev: proc_meta.dev(), ino: proc_meta.ino() })
    }

    pub fn verify_still_matches(&self) -> Result<()> {
        let cur = Self::verify_current()?;
        ensure!(
            (cur.dev, cur.ino) == (self.dev, self.ino) && cur.canonical_path == self.canonical_path,
            "cua executable changed on disk during launch; restart cua"
        );
        Ok(())
    }

    pub fn checkout_root(&self) -> Option<PathBuf> {
        let profile = self.canonical_path.parent()?;
        let target = profile.parent()?;
        let repo = target.parent()?;
        let is_dev_bin = self.canonical_path.file_name() == Some(OsStr::new("cua"))
            && matches!(profile.file_name().and_then(OsStr::to_str), Some("debug" | "release"))
            && target.file_name() == Some(OsStr::new("target"));
        is_dev_bin.then(|| repo.to_path_buf())
    }
}

pub fn resolve_checkout_local_deps(exe: &VerifiedExe) -> Option<PathBuf> {
    exe.checkout_root().map(|repo| repo.join("private-desktop/.deps/usr"))
}

pub fn validate_tablet_so(raw_path: &Path, uid: u32) -> Result<PathBuf> {
    let text = check_clean_utf8(raw_path, "tablet.so")?;
    ensure!(raw_path.is_absolute(), "tablet.so path must be absolute: {text}");
    let path = normalize_no_resolve(raw_path)?;
    let parent = path.parent().context("tablet.so path has no parent")?;
    if parent != Path::new("/") {
        validate_ancestors(parent, uid, false, false, true)?;
    }
    let pmeta = fs::symlink_metadata(parent)
        .with_context(|| format!("inspect tablet.so parent {}", parent.display()))?;
    let req_root = is_system_install_path(&path) || (uid != 0 && pmeta.uid() == 0);
    check_owner_uid(pmeta.uid(), parent, uid, req_root)?;
    let st = fs::symlink_metadata(&path)
        .with_context(|| format!("tablet preload helper missing: {}", path.display()))?;
    ensure!(
        !st.file_type().is_symlink() && st.is_file() && (st.mode() & 0o022) == 0,
        "tablet preload helper must be a non-writable regular file: {}",
        path.display()
    );
    check_owner_uid(st.uid(), &path, uid, req_root)?;
    Ok(path)
}

pub fn resolve_tablet_so(exe: &VerifiedExe, override_env: Option<&OsStr>, uid: u32) -> Result<PathBuf> {
    if let Some(raw_ov) = override_env {
        let ov_s = raw_ov.to_str().context("KMSCUA_TABLET_SO is not valid UTF-8")?;
        ensure!(!ov_s.is_empty() && !ov_s.chars().any(char::is_control), "invalid KMSCUA_TABLET_SO");
        let ov_path = Path::new(ov_s);
        ensure!(ov_path.is_absolute(), "KMSCUA_TABLET_SO must be an absolute path: {ov_s}");
        return validate_tablet_so(ov_path, uid).context("invalid KMSCUA_TABLET_SO override");
    }

    let mut candidates = Vec::new();
    if let Some(prefix) = exe.canonical_path.parent().and_then(Path::parent) {
        candidates.push(prefix.join("lib/kmscua/tablet.so"));
    }
    if let Some(repo) = exe.checkout_root() {
        candidates.push(repo.join("private-desktop/.deps/tablet.so"));
    }
    let default_sys = PathBuf::from("/usr/local/lib/kmscua/tablet.so");
    if !candidates.contains(&default_sys) {
        candidates.push(default_sys);
    }

    for cand in candidates {
        match fs::symlink_metadata(&cand) {
            Ok(_) => return validate_tablet_so(&cand, uid),
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("inspect {}", cand.display())),
        }
    }
    bail!(
        "tablet preload helper not found (install with packaging/install.sh --with-tablet, run private-desktop/build-tablet, or set KMSCUA_TABLET_SO=/abs/path/to/tablet.so)"
    )
}

fn validate_deps_parent(deps_parent: &Path, my_uid: u32) -> Result<Option<bool>> {
    let helper_root = deps_parent.parent().context("missing .deps helper root")?;
    let hst = match fs::symlink_metadata(helper_root) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    validate_ancestors(helper_root, my_uid, false, false, true)?;
    let mut req_root = is_system_install_path(helper_root) || (my_uid != 0 && hst.uid() == 0);
    check_owner_uid(hst.uid(), helper_root, my_uid, req_root)?;
    let pst = match fs::symlink_metadata(deps_parent) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        !pst.file_type().is_symlink() && pst.is_dir() && (pst.mode() & 0o022) == 0,
        "unsafe or writable .deps directory: {}",
        deps_parent.display()
    );
    req_root = req_root || (my_uid != 0 && pst.uid() == 0);
    check_owner_uid(pst.uid(), deps_parent, my_uid, req_root)?;
    Ok(Some(req_root))
}

fn validate_deps_subtree(sub_path: &Path, uid: u32, require_root: bool) -> Result<()> {
    let rst = fs::symlink_metadata(sub_path)?;
    let mut visited = HashSet::new();
    visited.insert((rst.dev(), rst.ino()));
    let mut stack = vec![sub_path.to_path_buf()];
    while let Some(cur_dir) = stack.pop() {
        for entry in fs::read_dir(&cur_dir)? {
            let entry = entry?;
            let ep = entry.path();
            let est = fs::symlink_metadata(&ep)?;
            check_owner_uid(est.uid(), &ep, uid, require_root)?;
            if est.file_type().is_symlink() {
                let target = fs::canonicalize(&ep)
                    .with_context(|| format!("broken symlink in .deps: {}", ep.display()))?;
                let tst = fs::symlink_metadata(&target)
                    .with_context(|| format!("broken symlink in .deps: {}", ep.display()))?;
                ensure!(
                    !tst.file_type().is_symlink()
                        && (tst.is_file() || tst.is_dir())
                        && (tst.mode() & 0o022) == 0,
                    "unsafe or writable symlink target in .deps: {}",
                    ep.display()
                );
                if let Some(tp) = target.parent().filter(|p| *p != Path::new("/")) {
                    validate_ancestors(tp, uid, false, false, true)?;
                    let tp_st = fs::symlink_metadata(tp)?;
                    check_owner_uid(tp_st.uid(), tp, uid, require_root)?;
                }
                check_owner_uid(tst.uid(), &target, uid, require_root)?;
                if tst.is_dir() && visited.insert((tst.dev(), tst.ino())) {
                    stack.push(target);
                }
            } else if est.is_dir() || est.is_file() {
                ensure!((est.mode() & 0o022) == 0, "writable entry refused in .deps: {}", ep.display());
                if est.is_dir() && visited.insert((est.dev(), est.ino())) {
                    stack.push(ep);
                }
            } else {
                bail!("unexpected special file in .deps: {}", ep.display());
            }
        }
    }
    Ok(())
}

pub fn validate_local_deps_usr(local_deps: Option<&Path>, uid: u32) -> Result<Option<PathBuf>> {
    let Some(local_deps) = local_deps else {
        return Ok(None);
    };
    let deps_parent = local_deps.parent().context("missing .deps parent")?;
    let Some(req_root) = validate_deps_parent(deps_parent, uid)? else {
        return Ok(None);
    };
    let ust = match fs::symlink_metadata(local_deps) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    check_owner_uid(ust.uid(), local_deps, uid, req_root)?;
    ensure!(
        ust.file_type().is_symlink() || ust.is_dir(),
        "expected directory or symlink at {}",
        local_deps.display()
    );
    let real_usr = fs::canonicalize(local_deps)
        .with_context(|| format!("broken .deps/usr target: {}", local_deps.display()))?;
    let real_s = real_usr
        .to_str()
        .with_context(|| format!("non-UTF-8 canonical .deps/usr path: {}", real_usr.display()))?;
    ensure!(
        !real_s.chars().any(|c| matches!(c, ':' | ';' | '$') || (c as u32) < 32 || (c as u32) == 127),
        "unsafe characters in canonical .deps/usr path: {real_s}"
    );
    validate_ancestors(&real_usr, uid, false, false, true)?;
    let rst = fs::symlink_metadata(&real_usr)?;
    check_owner_uid(rst.uid(), &real_usr, uid, req_root)?;
    for sub in ["bin", "lib"] {
        let sp = real_usr.join(sub);
        let sst = match fs::symlink_metadata(&sp) {
            Ok(s) => s,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        ensure!(
            !sst.file_type().is_symlink() && sst.is_dir() && (sst.mode() & 0o022) == 0,
            "unsafe .deps/usr/{sub} entry: {}",
            sp.display()
        );
        check_owner_uid(sst.uid(), &sp, uid, req_root)?;
        validate_deps_subtree(&sp, uid, req_root)?;
    }
    Ok(Some(real_usr))
}

fn validate_trusted_path_entry(p: &Path, uid: u32, require_root: bool) -> Option<String> {
    let s = p
        .to_str()
        .filter(|s| p.is_absolute() && !s.is_empty() && !s.chars().any(|c| c.is_control() || c == ':'))?;
    let _ = s;
    let lmeta = fs::symlink_metadata(p).ok()?;
    check_owner_uid(lmeta.uid(), p, uid, require_root || is_system_install_path(p)).ok()?;
    let real = fs::canonicalize(p).ok()?;
    let real_s = real.to_str().filter(|r| !r.is_empty() && !r.chars().any(|c| c.is_control() || c == ':'))?;
    validate_ancestors(&real, uid, false, false, true).ok()?;
    let rmeta = fs::symlink_metadata(&real).ok()?;
    check_owner_uid(rmeta.uid(), &real, uid, require_root || is_system_install_path(&real)).ok()?;
    Some(real_s.to_owned())
}

pub fn build_controlled_path(uid: u32, raw_path: Option<&OsStr>) -> Result<String> {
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

pub fn validated_xdg_runtime_dir(uid: u32) -> Option<String> {
    let text = std::env::var_os("XDG_RUNTIME_DIR")?.into_string().ok()?;
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    let p = Path::new(&text);
    validate_ancestors(p, uid, false, false, true).ok()?;
    let meta = fs::symlink_metadata(p).ok()?;
    (meta.is_dir() && meta.uid() == uid && (meta.mode() & 0o077) == 0).then_some(text)
}
