use anyhow::{anyhow, ensure, Context as _};
use rustix::fs::{lstat, mkdir, unlink, OFlags};
use rustix::io::{write, Errno};
use rustix::process::{getpid, getuid};
use std::os::fd::OwnedFd;
use std::os::unix::net::{SocketAddr, UnixListener};

const TMP_UNIX_DIR: &str = "/tmp";
const X11_TMP_UNIX_DIR: &str = "/tmp/.X11-unix";

struct Unlink(String);
impl Drop for Unlink {
    fn drop(&mut self) {
        let _ = unlink(&self.0);
    }
}

pub(super) struct X11Connection {
    pub(super) display_name: String,
    pub(super) abstract_fd: Option<OwnedFd>,
    pub(super) unix_fd: OwnedFd,
    _unix_guard: Unlink,
    _lock_guard: Unlink,
}

fn ensure_x11_unix_dir() -> anyhow::Result<()> {
    match mkdir(X11_TMP_UNIX_DIR, 0o1777.into()) {
        Ok(()) => Ok(()),
        Err(Errno::EXIST) => {
            ensure_x11_unix_perms().context("wrong X11 directory permissions")?;
            Ok(())
        }
        Err(err) => Err(err).context("error creating X11 directory"),
    }
}

fn ensure_x11_unix_perms() -> anyhow::Result<()> {
    let x11_tmp = lstat(X11_TMP_UNIX_DIR).context("error checking X11 directory permissions")?;
    let tmp = lstat(TMP_UNIX_DIR).context("error checking /tmp directory permissions")?;

    ensure!(
        x11_tmp.st_uid == tmp.st_uid || x11_tmp.st_uid == getuid().as_raw(),
        "wrong ownership for X11 directory"
    );
    ensure!(
        (x11_tmp.st_mode & 0o022) == 0o022,
        "X11 directory is not writable"
    );
    ensure!(
        (x11_tmp.st_mode & 0o1000) == 0o1000,
        "X11 directory is missing the sticky bit"
    );
    Ok(())
}

fn pick_x11_display(start: u32) -> anyhow::Result<(u32, OwnedFd, Unlink)> {
    for n in start..start + 50 {
        let lock_path = format!("/tmp/.X{n}-lock");
        let flags = OFlags::WRONLY | OFlags::CLOEXEC | OFlags::CREATE | OFlags::EXCL;
        let Ok(lock_fd) = rustix::fs::open(&lock_path, flags, 0o444.into()) else {
            continue;
        };
        return Ok((n, lock_fd, Unlink(lock_path)));
    }
    Err(anyhow!("no free X11 display found after 50 attempts"))
}

#[cfg(target_os = "linux")]
fn bind_to_abstract_socket(display: u32) -> anyhow::Result<UnixListener> {
    use std::os::linux::net::SocketAddrExt;

    let name = format!("/tmp/.X11-unix/X{display}");
    let addr = SocketAddr::from_abstract_name(name).unwrap();
    Ok(UnixListener::bind_addr(&addr)?)
}

fn bind_to_unix_socket(display: u32) -> anyhow::Result<(UnixListener, Unlink)> {
    let name = format!("/tmp/.X11-unix/X{display}");
    let addr = SocketAddr::from_pathname(&name).unwrap();
    let _ = unlink(&name);
    let guard = Unlink(name);
    Ok((UnixListener::bind_addr(&addr)?, guard))
}

pub(super) fn setup_connection(start_display: u32) -> anyhow::Result<X11Connection> {
    ensure_x11_unix_dir()?;

    let mut n = start_display;
    let mut attempt = 0;
    let (display, lock_guard, a, u, unix_guard) = loop {
        let (display, lock_fd, lock_guard) = pick_x11_display(n)?;
        let pid_string = format!("{:>10}\n", getpid().as_raw_nonzero());
        write(&lock_fd, pid_string.as_bytes()).context("error writing PID to X11 lock file")?;
        drop(lock_fd);

        #[cfg(target_os = "linux")]
        let a_res = bind_to_abstract_socket(display);
        #[cfg(not(target_os = "linux"))]
        let a_res: anyhow::Result<UnixListener> = Err(anyhow!("unsupported"));

        match (a_res, bind_to_unix_socket(display)) {
            (Ok(a), Ok((u, g))) => break (display, lock_guard, Some(a), u, g),
            (Err(_), Ok((u, g))) if cfg!(not(target_os = "linux")) => {
                break (display, lock_guard, None, u, g)
            }
            (Err(err), _) | (_, Err(err)) => {
                if attempt >= 50 {
                    return Err(err).context("failed opening X11 sockets");
                }
                n = display + 1;
                attempt += 1;
            }
        }
    };

    Ok(X11Connection {
        display_name: format!(":{display}"),
        abstract_fd: a.map(OwnedFd::from),
        unix_fd: OwnedFd::from(u),
        _unix_guard: unix_guard,
        _lock_guard: lock_guard,
    })
}

pub(super) fn clear_out_pending_connections(fd: OwnedFd) {
    let listener = UnixListener::from(fd);
    let _ = listener.set_nonblocking(true);
    while listener.accept().is_ok() {}
    let _ = listener.set_nonblocking(false);
}
