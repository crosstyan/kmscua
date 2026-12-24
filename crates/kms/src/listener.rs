use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Result};
use rustix::net::{connect, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

fn identity(path: &Path) -> Result<(u64, u64)> {
    let file = path.symlink_metadata()?;
    ensure!(file.file_type().is_socket(), "{} is not a Unix socket", path.display());
    Ok((file.dev(), file.ino()))
}

#[derive(Debug)]
pub struct Listener {
    pub socket: UnixListener,
    path: PathBuf,
    id: (u64, u64),
}

impl Listener {
    pub fn bind(path: &Path, mode: u32) -> Result<Self> {
        let socket = match UnixListener::bind(path) {
            Err(e) if e.kind() == ErrorKind::AddrInUse => {
                let previous = identity(path)?;
                let flags = SocketFlags::NONBLOCK | SocketFlags::CLOEXEC;
                let probe = socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None)?;
                let result = connect(&probe, &SocketAddrUnix::new(path)?);
                ensure!(result == Err(rustix::io::Errno::CONNREFUSED), "socket already in use");
                ensure!(identity(path)? == previous, "listener changed during startup");
                fs::remove_file(path)?;
                UnixListener::bind(path)
            }
            result => result,
        }?;
        let listener = Self { socket, path: path.into(), id: identity(path)? };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(listener)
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
    Ok(())
}
