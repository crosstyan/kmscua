use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{ensure, Result};
use rustix::net::{connect, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

static STAGE_SEQ: AtomicUsize = AtomicUsize::new(0);

fn identity(path: &Path) -> Result<(u64, u64)> {
    let file = path.symlink_metadata()?;
    ensure!(file.file_type().is_socket(), "{} is not a Unix socket", path.display());
    Ok((file.dev(), file.ino()))
}

fn remove_stale_socket(path: &Path) -> Result<()> {
    let previous = identity(path)?;
    let flags = SocketFlags::NONBLOCK | SocketFlags::CLOEXEC;
    let probe = socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None)?;
    let result = connect(&probe, &SocketAddrUnix::new(path)?);
    ensure!(result == Err(rustix::io::Errno::CONNREFUSED), "socket already in use");
    ensure!(identity(path)? == previous, "listener changed during startup");
    fs::remove_file(path)?;
    Ok(())
}

fn bind_with_mode(path: &Path, mode: u32) -> Result<(UnixListener, (u64, u64))> {
    // Validate the final Unix socket path with std::os::unix::net::SocketAddr so we reject
    // paths >= 108 bytes consistently with UnixStream::connect (which requires a NUL byte).
    SocketAddr::from_pathname(path)
        .map_err(|e| anyhow::anyhow!("invalid socket path {}: {e}", path.display()))?;

    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let target_name = path.file_name();
    let mut stage = None;
    for _ in 0..64 {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir_name = format!(".k{seq}");
        if target_name.is_some_and(|n| n == dir_name.as_str()) {
            continue;
        }
        let candidate = parent.join(&dir_name);
        let tmp = candidate.join("s");
        ensure!(
            SocketAddr::from_pathname(&tmp).is_ok(),
            "socket directory {} too long for private staging",
            parent.display()
        );
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&candidate) {
            Ok(()) => {
                stage = Some((candidate, tmp));
                break;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let (stage, tmp) = stage.ok_or_else(|| anyhow::anyhow!("could not create private staging directory"))?;
    let staged = (|| -> Result<(UnixListener, (u64, u64))> {
        let socket = UnixListener::bind(&tmp)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        let id = identity(&tmp)?;
        match fs::hard_link(&tmp, path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                remove_stale_socket(path)?;
                fs::hard_link(&tmp, path)?;
            }
            Err(e) => return Err(e.into()),
        }
        let _ = fs::remove_file(&tmp);
        Ok((socket, id))
    })();
    let _ = fs::remove_dir_all(&stage);
    staged
}

#[derive(Debug)]
pub struct Listener {
    pub socket: UnixListener,
    path: PathBuf,
    id: (u64, u64),
}

impl Listener {
    pub fn bind(path: &Path, mode: u32) -> Result<Self> {
        let (socket, id) = bind_with_mode(path, mode)?;
        Ok(Self { socket, path: path.into(), id })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if identity(&self.path).is_ok_and(|id| id == self.id) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[test]
fn replace_only_stale_sockets() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("control.sock");
    drop(UnixListener::bind(&path)?);
    let live = Listener::bind(&path, 0o600)?;
    assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
    // Verify published hard-linked socket accepts real connections.
    let client = std::os::unix::net::UnixStream::connect(&path)?;
    let (_accepted, _) = live.socket.accept()?;
    drop(client);
    assert!(Listener::bind(&path, 0o660).is_err());
    assert_eq!(identity(&path)?, live.id);
    fs::remove_file(&path)?;
    let next = Listener::bind(&path, 0o660)?;
    drop(live);
    assert_eq!(identity(&path)?, next.id);
    drop(next);
    assert!(!path.exists());
    fs::write(&path, b"keep")?;
    assert!(Listener::bind(&path, 0o600).is_err());
    assert_eq!(fs::read(&path)?, b"keep");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&path, &link)?;
    assert!(Listener::bind(&link, 0o600).is_err());
    assert!(link.is_symlink());

    // Exact AF_UNIX SUN_LEN boundary (with NUL terminator): 107 bytes succeeds and connects,
    // 108 and 109 bytes fail upfront without publishing anything.
    let prefix_len = dir.path().as_os_str().len() + 1;
    let make_len = |total: usize| {
        assert!(total > prefix_len);
        dir.path().join("a".repeat(total - prefix_len))
    };
    let path_107 = make_len(107);
    assert_eq!(path_107.as_os_str().len(), 107);
    let live_107 = Listener::bind(&path_107, 0o600)?;
    let conn_107 = std::os::unix::net::UnixStream::connect(&path_107)?;
    let _ = live_107.socket.accept()?;
    drop(conn_107);
    drop(live_107);

    for bad_len in [108, 109] {
        let bad_path = make_len(bad_len);
        assert_eq!(bad_path.as_os_str().len(), bad_len);
        assert!(Listener::bind(&bad_path, 0o600).is_err(), "length {bad_len} must be rejected");
        assert!(!bad_path.exists(), "length {bad_len} must not publish a file");
    }

    // Binding a socket whose basename matches the next `.k{seq}` staging name must skip it.
    let same_name = dir.path().join(format!(".k{}", STAGE_SEQ.load(Ordering::Relaxed)));
    let bound_same = Listener::bind(&same_name, 0o600)?;
    assert_eq!(same_name.metadata()?.mode() & 0o777, 0o600);
    drop(bound_same);
    assert!(!same_name.exists());

    // Pre-existing staging collision retries cleanly without falling back to un-staged bind.
    let collision = dir.path().join(format!(".k{}", STAGE_SEQ.load(Ordering::Relaxed)));
    fs::create_dir(&collision)?;
    let collided_sock = dir.path().join("after-collision.sock");
    let bound = Listener::bind(&collided_sock, 0o600)?;
    assert_eq!(collided_sock.metadata()?.mode() & 0o777, 0o600);
    drop(bound);
    fs::remove_dir(&collision)?;
    Ok(())
}
