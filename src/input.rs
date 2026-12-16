//! Raw evdev keyboard and pointer input, read directly from
//! `/dev/input/event*` - no compositor or seat daemon required, only
//! membership in the `input` group (the NixOS module grants this to the
//! greeter's user).

use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

use evdev::{EventSummary, EventType, KeyCode, RelativeAxisCode};

use crate::keymap::{self, Key};

pub enum InputEvent {
    Key(Key),
    /// Relative pointer motion, in device units (roughly pixels).
    MouseMove { dx: f32, dy: f32 },
    /// The primary (left) mouse button changed state.
    MouseButton { pressed: bool },
    /// Ctrl+Alt+F<n>: switch to virtual terminal `n`.
    SwitchVt(u16),
}

/// `_IOW('E', 0x90, int)`: grab (1) or release (0) an evdev device.
const EVIOCGRAB: libc::c_ulong = 0x4004_4590;

/// Lets the main thread hand the input devices over while the greeter's VT
/// is in the background, and take them back when it returns.
///
/// While paused the devices aren't grabbed, so the kernel (and whatever runs
/// on the active VT) gets every key again, including Ctrl+Alt+Fn to come
/// back. Our readers still receive those events too, since an ungrabbed
/// device delivers to every reader; they only keep their modifier state up
/// to date and drop the rest, so nothing typed on another VT (a password at
/// a tty login, say) ever reaches the greeter.
#[derive(Default)]
pub struct InputControl {
    paused: AtomicBool,
    /// Raw fds of the devices the reader threads own. A thread removes its
    /// fd before its device is closed, so a reused fd number is never
    /// ioctl'd here.
    fds: Mutex<Vec<RawFd>>,
}

impl InputControl {
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Releases every device grab and starts discarding input.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Release);
        for &fd in self.fds.lock().unwrap().iter() {
            set_grab(fd, false);
        }
    }

    /// Grabs every device again and stops discarding input.
    pub fn resume(&self) {
        for &fd in self.fds.lock().unwrap().iter() {
            set_grab(fd, true);
        }
        self.paused.store(false, Ordering::Release);
    }

    fn track(&self, fd: RawFd) {
        self.fds.lock().unwrap().push(fd);
    }

    fn forget(&self, fd: RawFd) {
        self.fds.lock().unwrap().retain(|&f| f != fd);
    }
}

fn set_grab(fd: RawFd, grab: bool) {
    // Safety: `fd` is an evdev device still owned by its reader thread (see
    // `InputControl::fds`); EVIOCGRAB takes its argument by value.
    let rc = unsafe { libc::ioctl(fd, EVIOCGRAB as _, libc::c_int::from(grab)) };
    // EBUSY on grab: already grabbed (by us or someone else); EINVAL on
    // release: wasn't grabbed. Neither changes what we do next.
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        log::debug!("EVIOCGRAB({grab}) on fd {fd}: {err}");
    }
}

/// The VT for an F-key with Ctrl+Alt held: F1..F12 -> 1..12.
fn vt_for_fkey(code: KeyCode) -> Option<u16> {
    Some(match code {
        KeyCode::KEY_F1 => 1,
        KeyCode::KEY_F2 => 2,
        KeyCode::KEY_F3 => 3,
        KeyCode::KEY_F4 => 4,
        KeyCode::KEY_F5 => 5,
        KeyCode::KEY_F6 => 6,
        KeyCode::KEY_F7 => 7,
        KeyCode::KEY_F8 => 8,
        KeyCode::KEY_F9 => 9,
        KeyCode::KEY_F10 => 10,
        KeyCode::KEY_F11 => 11,
        KeyCode::KEY_F12 => 12,
        _ => return None,
    })
}

/// Spawns one reader thread per detected keyboard device and forwards
/// decoded key presses to `tx`. Devices that appear later (e.g. USB
/// keyboards hotplugged after startup) are not picked up; that's a
/// reasonable simplification for a greeter running for a short, bounded
/// session.
pub fn spawn_keyboard_readers(tx: Sender<InputEvent>, control: &Arc<InputControl>) {
    let mut found = 0;
    for (path, mut device) in evdev::enumerate() {
        let is_keyboard = device
            .supported_events()
            .contains(EventType::KEY)
            && device
                .supported_keys()
                .is_some_and(|keys| keys.contains(KeyCode::KEY_ENTER));
        if !is_keyboard {
            continue;
        }
        // Grab the device exclusively so the kernel VT keyboard driver
        // doesn't also see these events - without this, typed characters
        // (including the password) get echoed in plaintext to the
        // greeter's console/tty.
        if let Err(err) = device.grab() {
            log::warn!("could not grab keyboard device {} ({err}) - input may echo to the console", path.display());
        }
        found += 1;
        let tx = tx.clone();
        let control = control.clone();
        control.track(device.as_raw_fd());
        log::info!("reading keyboard input from {}", path.display());
        thread::spawn(move || run_keyboard_reader(device, tx, control));
    }
    if found == 0 {
        log::warn!("no keyboard devices found under /dev/input - is the greeter user in the 'input' group?");
    }
}

fn run_keyboard_reader(mut device: evdev::Device, tx: Sender<InputEvent>, control: Arc<InputControl>) {
    let fd = device.as_raw_fd();
    let mut shift_held = false;
    let mut ctrl_held = false;
    let mut alt_held = false;
    loop {
        let events = match device.fetch_events() {
            Ok(events) => events,
            Err(err) => {
                log::warn!("keyboard read error: {err}");
                control.forget(fd);
                return;
            }
        };
        for ev in events {
            let EventSummary::Key(_, code, value) = ev.destructure() else {
                continue;
            };
            // value: 0 = release, 1 = press, 2 = autorepeat.
            if keymap::is_shift(code) {
                shift_held = value != 0;
                continue;
            }
            if keymap::is_ctrl(code) {
                ctrl_held = value != 0;
                continue;
            }
            if keymap::is_alt(code) {
                alt_held = value != 0;
                continue;
            }
            // Another VT is in front: the kernel handles these keys there.
            if value == 0 || control.is_paused() {
                continue;
            }
            if ctrl_held && alt_held {
                // Ctrl+Alt+Fn switches VTs (and must never fall through to
                // F1/F2's shutdown/reboot prompts); repeats are ignored.
                if let Some(vt) = vt_for_fkey(code) {
                    if value == 1 && tx.send(InputEvent::SwitchVt(vt)).is_err() {
                        control.forget(fd);
                        return;
                    }
                    continue;
                }
            }
            let key = if ctrl_held && code == KeyCode::KEY_BACKSPACE {
                Some(Key::ClearField)
            } else {
                keymap::map_key(code, shift_held)
            };
            if let Some(key) = key
                && tx.send(InputEvent::Key(key)).is_err()
            {
                control.forget(fd);
                return;
            }
        }
    }
}

/// Spawns one reader thread per detected mouse (a device with relative X/Y
/// motion and a left button - trackpads report the same shape once the
/// kernel's libinput-less pointer emulation is in play, so this picks those
/// up too). A greeter with no pointer attached simply drives none of these
/// threads; the cursor stays hidden until one shows up.
pub fn spawn_pointer_readers(tx: Sender<InputEvent>, control: &Arc<InputControl>) {
    let mut found = 0;
    for (path, mut device) in evdev::enumerate() {
        let is_pointer = device
            .supported_relative_axes()
            .is_some_and(|axes| axes.contains(RelativeAxisCode::REL_X) && axes.contains(RelativeAxisCode::REL_Y))
            && device
                .supported_keys()
                .is_some_and(|keys| keys.contains(KeyCode::BTN_LEFT));
        if !is_pointer {
            continue;
        }
        if let Err(err) = device.grab() {
            log::warn!("could not grab pointer device {} ({err})", path.display());
        }
        found += 1;
        let tx = tx.clone();
        let control = control.clone();
        control.track(device.as_raw_fd());
        log::info!("reading pointer input from {}", path.display());
        thread::spawn(move || run_pointer_reader(device, tx, control));
    }
    if found == 0 {
        log::info!("no pointer devices found under /dev/input - mouse input disabled");
    }
}

fn run_pointer_reader(mut device: evdev::Device, tx: Sender<InputEvent>, control: Arc<InputControl>) {
    let fd = device.as_raw_fd();
    loop {
        let events = match device.fetch_events() {
            Ok(events) => events,
            Err(err) => {
                log::warn!("pointer read error: {err}");
                control.forget(fd);
                return;
            }
        };
        if control.is_paused() {
            continue;
        }
        for ev in events {
            let sent = match ev.destructure() {
                EventSummary::RelativeAxis(_, RelativeAxisCode::REL_X, v) => {
                    tx.send(InputEvent::MouseMove { dx: v as f32, dy: 0.0 })
                }
                EventSummary::RelativeAxis(_, RelativeAxisCode::REL_Y, v) => {
                    tx.send(InputEvent::MouseMove { dx: 0.0, dy: v as f32 })
                }
                EventSummary::Key(_, KeyCode::BTN_LEFT, value) => {
                    tx.send(InputEvent::MouseButton { pressed: value != 0 })
                }
                _ => continue,
            };
            if sent.is_err() {
                control.forget(fd);
                return;
            }
        }
    }
}
