use anyhow::{ensure, Context, Result};
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

#[derive(Clone, Copy, clap::ValueEnum)]
pub(super) enum Clipboard {
    Isolated,
    Shared,
}

// Keep each app and the private bus in separate groups, including any helpers
// they start. Children must not inherit calloop's blocked shutdown signals.
pub(super) fn child_group(cmd: &mut Command) {
    cmd.process_group(0);
    unsafe {
        cmd.pre_exec(|| {
            let mut mask = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGTERM);
            libc::sigaddset(&mut mask, libc::SIGINT);
            if libc::sigprocmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

pub(super) struct SessionBus {
    child: Child,
    pub address: String,
}

impl SessionBus {
    pub fn running(&mut self) -> Result<bool> {
        Ok(self.child.try_wait()?.is_none())
    }

    pub fn start(display: &str, x11: Option<&str>) -> Result<Self> {
        // Activated services must also use the inner displays.
        let mut cmd = Command::new("dbus-daemon");
        cmd.args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env("WAYLAND_DISPLAY", display)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        if let Some(x11) = x11 {
            cmd.env("DISPLAY", x11);
        }
        child_group(&mut cmd);
        unsafe {
            cmd.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut bus = Self {
            child: cmd.spawn().context("starting private dbus-daemon")?,
            address: String::new(),
        };
        BufReader::new(bus.child.stdout.take().unwrap()).read_line(&mut bus.address)?;
        bus.address.truncate(bus.address.trim_end().len());
        ensure!(!bus.address.is_empty(), "dbus-daemon returned no address");
        Ok(bus)
    }
}

impl Drop for SessionBus {
    fn drop(&mut self) {
        // D-Bus activation can leave workers running after the bus disappears.
        // Only signal the group while its leader still belongs to this session.
        if self.running().unwrap_or(false) {
            unsafe { libc::kill(-(self.child.id() as i32), libc::SIGTERM) };
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn clipboard_modes() {
    use clap::ValueEnum;
    assert!(matches!(
        Clipboard::from_str("isolated", false),
        Ok(Clipboard::Isolated)
    ));
    assert!(matches!(
        Clipboard::from_str("shared", false),
        Ok(Clipboard::Shared)
    ));
    assert_eq!(Clipboard::value_variants().len(), 2);
}
