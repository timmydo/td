//! A single untranslated AT keyboard on an i8042 controller.
use crate::invalid;
use std::{
    io,
    os::unix::{fs::PermissionsExt, net::UnixDatagram},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Condvar, Mutex, MutexGuard,
    },
    time::Duration,
};

const WAIT: Duration = Duration::from_millis(100);
const AUX_DISABLED: u8 = 0x20;
const KBD_DISABLED: u8 = 0x10;

pub(super) fn endpoint(path: &Path) -> io::Result<UnixDatagram> {
    td_fs::check_private_socket_parent(path)?;
    let socket = UnixDatagram::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    socket.set_read_timeout(Some(WAIT))?;
    Ok(socket)
}

#[derive(Default)]
pub(super) struct Keyboard {
    state: Mutex<Controller>,
    space: Condvar,
}

impl Keyboard {
    fn lock(&self) -> io::Result<MutexGuard<'_, Controller>> {
        self.state
            .lock()
            .map_err(|_| invalid("keyboard lock poisoned"))
    }
    pub(super) fn port(
        &self,
        port: u16,
        read: bool,
        value: &mut u8,
        mut line: impl FnMut(bool) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut state = self.lock()?;
        let before = state.irq();
        let consumed = state.port(port, read, value);
        let after = state.irq();
        if before && (consumed || !after) {
            line(false)?;
        }
        if after && (consumed || !before) {
            line(true)?;
        }
        if consumed {
            self.space.notify_one();
        }
        Ok(())
    }
    pub(super) fn listen(
        &self,
        socket: UnixDatagram,
        stopped: &AtomicBool,
        mut line: impl FnMut(bool) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut message = [0; 3];
        while !stopped.load(Ordering::Acquire) {
            let (flags, code) = match socket.recv(&mut message) {
                Ok(2) => {
                    let [flags, code, _] = message;
                    (flags, code)
                }
                Ok(_) => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue
                }
                Err(e) => return Err(e),
            };
            if flags > 3 || !(1..=0x83).contains(&code) {
                continue;
            }
            let mut state = self.lock()?;
            loop {
                if stopped.load(Ordering::Acquire) {
                    return Ok(());
                }
                let before = state.irq();
                if state.key(flags, code) {
                    if !before && state.irq() {
                        line(true)?;
                    }
                    break;
                }
                (state, _) = self
                    .space
                    .wait_timeout(state, WAIT)
                    .map_err(|_| invalid("keyboard lock poisoned"))?;
            }
        }
        Ok(())
    }
}

struct Controller {
    mode: u8,
    scanning: bool,
    command: u8,
    parameter: u8,
    reply: Buffer<4>,
    keys: Buffer<64>,
}
impl Default for Controller {
    fn default() -> Self {
        Self {
            mode: AUX_DISABLED,
            scanning: false,
            command: 0,
            parameter: 0,
            reply: Buffer::default(),
            keys: Buffer::default(),
        }
    }
}
struct Buffer<const N: usize> {
    bytes: [u8; N],
    len: usize,
}
impl<const N: usize> Default for Buffer<N> {
    fn default() -> Self {
        Self {
            bytes: [0; N],
            len: 0,
        }
    }
}
impl<const N: usize> Buffer<N> {
    fn enqueue(&mut self, bytes: &[u8]) -> bool {
        let Some(dst) = self
            .bytes
            .get_mut(self.len..)
            .and_then(|s| s.get_mut(..bytes.len()))
        else {
            return false;
        };
        dst.copy_from_slice(bytes);
        self.len += bytes.len();
        true
    }
    fn pop(&mut self) -> Option<u8> {
        if self.len == 0 {
            return None;
        }
        let first = self.bytes.first().copied()?;
        self.bytes.rotate_left(1);
        self.len -= 1;
        Some(first)
    }
}
impl Controller {
    fn available(&self) -> bool {
        self.reply.len != 0 || (self.mode & KBD_DISABLED == 0 && self.keys.len != 0)
    }
    fn irq(&self) -> bool {
        self.mode & 1 != 0 && self.available()
    }
    fn respond(&mut self, data: &[u8]) {
        self.reply.len = 0;
        self.reply.enqueue(data);
    }
    // Keyboard input is gated independently of controller command responses.
    fn key(&mut self, flags: u8, code: u8) -> bool {
        if !self.scanning || self.mode & KBD_DISABLED != 0 {
            return true;
        }
        match flags {
            0 => self.keys.enqueue(&[code]),
            1 => self.keys.enqueue(&[0xf0, code]),
            2 => self.keys.enqueue(&[0xe0, code]),
            3 => self.keys.enqueue(&[0xe0, 0xf0, code]),
            _ => true,
        }
    }
    fn port(&mut self, port: u16, read: bool, value: &mut u8) -> bool {
        if read {
            if port == 0x64 {
                *value = 0x14 | u8::from(self.available()); // system flag and unlocked keylock
            } else {
                let next = self.reply.pop().or_else(|| {
                    if self.mode & KBD_DISABLED == 0 {
                        self.keys.pop()
                    } else {
                        None
                    }
                });
                *value = next.unwrap_or(0);
                return next.is_some();
            }
        } else if port == 0x64 {
            self.command = 0;
            match *value {
                0x20 => self.respond(&[self.mode]),
                0x60 | 0xd3 | 0xd4 => self.command = *value,
                0xaa => self.respond(&[0x55]),
                0xab => self.respond(&[0]),
                0xa9 => self.respond(&[1]),
                0xad => self.mode |= KBD_DISABLED,
                0xae => self.mode &= !KBD_DISABLED,
                _ => {}
            }
        } else {
            match std::mem::take(&mut self.command) {
                0x60 => self.mode = (*value & 0x15) | AUX_DISABLED,
                0xd3 | 0xd4 => (),
                _ => self.device(*value),
            }
        }
        false
    }
    fn device(&mut self, value: u8) {
        match std::mem::take(&mut self.parameter) {
            0xf0 if value == 0 => self.respond(&[0xfa, 2]),
            0xf0 if value != 2 => self.respond(&[0xfe]),
            0xed | 0xf3 | 0xf0 => self.respond(&[0xfa]),
            _ => match value {
                0xff => {
                    self.keys.len = 0;
                    self.scanning = false;
                    self.respond(&[0xfa, 0xaa]);
                }
                0xf2 => self.respond(&[0xfa, 0xab, 0x83]),
                0xee => self.respond(&[0xee]),
                0xed | 0xf3 | 0xf0 => {
                    self.parameter = value;
                    self.respond(&[0xfa]);
                }
                0xf4..=0xf6 => {
                    self.scanning = value != 0xf5;
                    self.keys.len = 0;
                    self.respond(&[0xfa]);
                }
                _ => self.respond(&[0xfe]),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn write(state: &mut Controller, port: u16, mut value: u8) {
        assert!(!state.port(port, false, &mut value));
    }
    fn read(state: &mut Controller, port: u16) -> u8 {
        let mut value = 0xff;
        state.port(port, true, &mut value);
        value
    }
    #[test]
    fn controller_probes_and_keyboard_negotiation_do_not_create_a_mouse() {
        let mut s = Controller::default();
        for (command, response) in [(0xaa, 0x55), (0xab, 0), (0xa9, 1)] {
            write(&mut s, 0x64, command);
            assert_eq!(read(&mut s, 0x64), 0x15);
            assert_eq!(read(&mut s, 0x60), response);
            assert_eq!(read(&mut s, 0x64), 0x14);
        }
        write(&mut s, 0x64, 0x60);
        write(&mut s, 0x60, 0x43);
        write(&mut s, 0x64, 0x20);
        assert_eq!(read(&mut s, 0x60), AUX_DISABLED | 1);
        write(&mut s, 0x64, 0xd4);
        write(&mut s, 0x60, 0xff);
        assert!(!s.available());
        for (command, answer) in [
            (0xf2, &[0xfa, 0xab, 0x83][..]),
            (0xf0, &[0xfa]),
            (0, &[0xfa, 2]),
        ] {
            write(&mut s, 0x60, command);
            for &byte in answer {
                assert!(s.irq());
                assert_eq!(read(&mut s, 0x60), byte);
            }
            assert!(!s.irq());
        }
    }

    #[test]
    fn disabled_input_is_ignored_and_extended_breaks_are_atomic_under_pressure() {
        let mut s = Controller::default();
        assert!(s.key(0, 0x1c) && !s.available());
        write(&mut s, 0x60, 0xf4);
        assert_eq!(read(&mut s, 0x60), 0xfa);
        write(&mut s, 0x64, 0xad);
        assert!(s.key(0, 0x1c) && !s.available());
        write(&mut s, 0x64, 0xae);
        for _ in 0..63 {
            assert!(s.key(0, 0x1c));
        }
        assert!(!s.key(3, 0x74));
        assert_eq!(s.keys.len, 63);
        for _ in 0..63 {
            assert_eq!(read(&mut s, 0x60), 0x1c);
        }
        assert!(s.key(3, 0x74));
        assert_eq!(
            [read(&mut s, 0x60), read(&mut s, 0x60), read(&mut s, 0x60)],
            [0xe0, 0xf0, 0x74]
        );
        assert!(!s.available());
    }
}
