//! Virtual terminal (VT) switching.
//!
//! The keyboard readers grab their devices exclusively (see `input.rs`), so
//! the kernel's own Ctrl+Alt+Fn handling never sees those keys while the
//! greeter is up. We switch VTs ourselves instead, on the VT greetd runs us
//! on: VT ioctls are only allowed on the caller's controlling terminal (or
//! with CAP_SYS_TTY_CONFIG). greetd makes our VT the controlling terminal
//! and connects it to stdin/stdout/stderr, so we use those.
//!
//! Leaving our VT also means letting go of the display and the input
//! devices, so the console (or whatever runs on the target VT) can use
//! them; `main.rs` does that around `activate` and polls `active` to notice
//! when we're switched back to.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

const VT_GETSTATE: libc::c_ulong = 0x5603;
const VT_ACTIVATE: libc::c_ulong = 0x5606;
/// Major device number of the `/dev/ttyN` virtual consoles.
const TTY_MAJOR: u32 = 4;
/// Minors 1..=63 are VTs; 0 is `/dev/tty0` and 64+ are serial ports.
const MAX_VT: u32 = 63;

#[repr(C)]
#[derive(Default)]
struct VtStat {
    v_active: libc::c_ushort,
    v_signal: libc::c_ushort,
    v_state: libc::c_ushort,
}

pub struct Vt {
    tty: OwnedFd,
    number: u16,
}

impl Vt {
    /// The VT we're running on: the first of stdin, stdout and stderr that
    /// is a virtual console. (`/dev/tty` would name it too, but `fstat` on
    /// that reports the `/dev/tty` alias itself, not which VT it is.)
    pub fn from_stdio() -> io::Result<Self> {
        let (stdin, stdout, stderr) = (io::stdin(), io::stdout(), io::stderr());
        let stdio: [BorrowedFd<'_>; 3] = [stdin.as_fd(), stdout.as_fd(), stderr.as_fd()];
        let mut seen = Vec::new();
        for fd in stdio {
            match vt_number(fd) {
                Ok(number) => return Ok(Vt { tty: fd.try_clone_to_owned()?, number }),
                Err(err) => seen.push(err.to_string()),
            }
        }
        Err(io::Error::other(format!("stdio is not a virtual console ({})", seen.join("; "))))
    }

    /// Our own VT number (the N of `/dev/ttyN`).
    pub fn number(&self) -> u16 {
        self.number
    }

    /// The VT currently shown, or `None` if it can't be queried.
    pub fn active(&self) -> Option<u16> {
        let mut stat = VtStat::default();
        // Safety: VT_GETSTATE writes one `struct vt_stat` to the pointer.
        let rc = unsafe { libc::ioctl(self.tty.as_raw_fd(), VT_GETSTATE as _, &mut stat) };
        (rc == 0).then_some(stat.v_active)
    }

    /// Asks the kernel to switch to VT `number`. Returns once the switch is
    /// queued; it completes asynchronously.
    pub fn activate(&self, number: u16) -> io::Result<()> {
        // Safety: VT_ACTIVATE takes the VT number by value.
        let rc = unsafe {
            libc::ioctl(self.tty.as_raw_fd(), VT_ACTIVATE as _, libc::c_int::from(number))
        };
        if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }
}

/// The N of `/dev/ttyN` if `fd` is a virtual console.
fn vt_number(fd: BorrowedFd<'_>) -> io::Result<u16> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // Safety: `fd` is open and `st` a valid out pointer.
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let is_char = st.st_mode & libc::S_IFMT == libc::S_IFCHR;
    let (major, minor) = (libc::major(st.st_rdev), libc::minor(st.st_rdev));
    if !is_char || major != TTY_MAJOR || minor == 0 || minor > MAX_VT {
        return Err(io::Error::other(format!("device {major}:{minor}")));
    }
    Ok(minor as u16)
}
