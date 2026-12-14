//! Physical evdev keys and absolute tablet reports for td-vmm.
use crate::{error, screen::View, Result};
use std::{
    io,
    os::unix::net::UnixDatagram,
    time::{Duration, Instant},
};
use td_fs::SocketPath;
use td_ui::pointer::{Event, Wheel};

fn socket(path: SocketPath) -> io::Result<UnixDatagram> {
    td_fs::check_private_socket(path.as_path())?;
    let tx = UnixDatagram::unbound()?;
    tx.connect(path.as_path())?;
    Ok(tx)
}

struct Device(Option<UnixDatagram>);

impl Device {
    fn send(&mut self, bytes: &[u8]) -> Result<()> {
        // Retire a failed device so shutdown cannot block on it again.
        let Some(socket) = self.0.take() else {
            return Ok(());
        };
        let end = Instant::now() + Duration::from_millis(100);
        loop {
            let remaining = end
                .checked_duration_since(Instant::now())
                .filter(|t| !t.is_zero())
                .ok_or_else(|| crate::diagnostic("input send deadline"))?;
            socket
                .set_write_timeout(Some(remaining))
                .map_err(|e| error("input timeout", e))?;
            match socket.send(bytes) {
                Ok(n) if n == bytes.len() => {
                    self.0 = Some(socket);
                    return Ok(());
                }
                Ok(_) => return Err(error("short input report", io::ErrorKind::WriteZero.into())),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(error("send input", e)),
            }
        }
    }
}

// Linux evdev codes 1 through 83 in physical order, including the keypad.
fn scan(key: u32, pressed: bool) -> Option<[u8; 2]> {
    const BASE: &[u8] = &[
        0x76, 0x16, 0x1e, 0x26, 0x25, 0x2e, 0x36, 0x3d, 0x3e, 0x46, 0x45, 0x4e, 0x55, 0x66, 0x0d,
        0x15, 0x1d, 0x24, 0x2d, 0x2c, 0x35, 0x3c, 0x43, 0x44, 0x4d, 0x54, 0x5b, 0x5a, 0x14, 0x1c,
        0x1b, 0x23, 0x2b, 0x34, 0x33, 0x3b, 0x42, 0x4b, 0x4c, 0x52, 0x0e, 0x12, 0x5d, 0x1a, 0x22,
        0x21, 0x2a, 0x32, 0x31, 0x3a, 0x41, 0x49, 0x4a, 0x59, 0x7c, 0x11, 0x29, 0x58, 0x05, 0x06,
        0x04, 0x0c, 0x03, 0x0b, 0x83, 0x0a, 0x01, 0x09, 0x77, 0x7e, 0x6c, 0x75, 0x7d, 0x7b, 0x6b,
        0x73, 0x74, 0x79, 0x69, 0x72, 0x7a, 0x70, 0x71,
    ];
    let (extended, code) = match key {
        1..=83 => (0, *BASE.get(key as usize - 1)?),
        86 => (0, 0x61),
        87 => (0, 0x78),
        88 => (0, 0x07),
        96 => (2, 0x5a),
        97 => (2, 0x14),
        98 => (2, 0x4a),
        100 => (2, 0x11),
        102 => (2, 0x6c),
        103 => (2, 0x75),
        104 => (2, 0x7d),
        105 => (2, 0x6b),
        106 => (2, 0x74),
        107 => (2, 0x69),
        108 => (2, 0x72),
        109 => (2, 0x7a),
        110 => (2, 0x70),
        111 => (2, 0x71),
        113 => (2, 0x23),
        114 => (2, 0x21),
        115 => (2, 0x32),
        125 => (2, 0x1f),
        126 => (2, 0x27),
        127 => (2, 0x2f),
        _ => return None,
    };
    Some([extended | u8::from(!pressed), code])
}

pub struct Input {
    keys: Device,
    tablet: Device,
    down: [bool; 128],
    pub repeating: Option<u32>,
    point: Option<(i32, i32)>,
    last: [u16; 2],
    buttons: u8,
    wheel: Wheel,
    motion: bool,
}

impl Input {
    pub fn new(keys: SocketPath, tablet: SocketPath) -> Result<Self> {
        Ok(Self::from_sockets(
            socket(keys).map_err(|e| error("keyboard socket", e))?,
            socket(tablet).map_err(|e| error("pointer socket", e))?,
        ))
    }

    fn from_sockets(keys: UnixDatagram, tablet: UnixDatagram) -> Self {
        Self {
            keys: Device(Some(keys)),
            tablet: Device(Some(tablet)),
            down: [false; 128],
            repeating: None,
            point: None,
            last: [0; 2],
            buttons: 0,
            wheel: Wheel::default(),
            motion: false,
        }
    }

    pub fn key(&mut self, key: u32, pressed: bool) -> Result<bool> {
        let Some(code) = scan(key, pressed) else {
            return Ok(false);
        };
        let Some(held) = self.down.get_mut(key as usize) else {
            return Ok(false);
        };
        if *held == pressed {
            return Ok(false);
        }
        self.keys.send(&code)?;
        *held = pressed;
        if pressed || self.repeating == Some(key) {
            self.repeating = None;
        }
        Ok(true)
    }

    pub fn send_repeat(&mut self) -> Result<()> {
        if let Some(code) = self.repeating.and_then(|key| scan(key, true)) {
            self.keys.send(&code)?;
        }
        Ok(())
    }

    pub fn release(&mut self) -> Result<()> {
        // Try both devices even if the other one has disconnected.
        let pointer = self.release_buttons();
        for key in 0..self.down.len() {
            self.key(key as u32, false)?;
        }
        pointer
    }

    fn report(&mut self, at: [u16; 2], buttons: u8, wheel: i8) -> Result<()> {
        let [x, y] = at;
        let [xl, xh] = x.to_le_bytes();
        let [yl, yh] = y.to_le_bytes();
        self.tablet.send(&[xl, xh, yl, yh, buttons, wheel as u8])?;
        self.last = at;
        self.buttons = buttons;
        self.motion = false;
        Ok(())
    }

    pub fn leave(&mut self) -> Result<()> {
        self.point = None;
        self.release_buttons()
    }

    fn release_buttons(&mut self) -> Result<()> {
        self.wheel = Wheel::default();
        self.motion = false;
        if self.buttons != 0 {
            self.report(self.last, 0, 0)?;
        }
        Ok(())
    }

    pub fn pointer(&mut self, event: Event, shown: Option<View>) -> Result<()> {
        let at = self.point.and_then(|p| shown?.point(p));
        match event {
            Event::Enter { x, y, .. } | Event::Motion(x, y) => {
                self.point = Some((x, y));
                self.motion = true;
            }
            Event::Leave(_) => self.leave()?,
            Event::Button {
                button, pressed, ..
            } => {
                let bit = match button {
                    272 => 1,
                    273 => 2,
                    _ => return Ok(()),
                };
                if pressed {
                    if let Some(at) = at {
                        self.report(at, self.buttons | bit, 0)?;
                    }
                } else if self.buttons & bit != 0 {
                    self.report(at.unwrap_or(self.last), self.buttons & !bit, 0)?;
                }
            }
            Event::Frame => {
                let (rows, _) = self.wheel.frame();
                if let Some(at) = at {
                    // Wheel reports three rows per notch. Linux REL_WHEEL is up-positive.
                    if rows != 0 {
                        for _ in 0..rows.unsigned_abs().div_ceil(3).min(8) {
                            self.report(at, self.buttons, -(rows.signum() as i8))?;
                        }
                    } else if self.motion {
                        self.report(at, self.buttons, 0)?;
                    }
                }
                self.motion = false;
            }
            other => self.wheel.update(other)?,
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn distinct_makes_breaks_and_extended_keys() {
        let mut found = std::collections::BTreeSet::new();
        for key in 0..=127 {
            if let Some([flags, code]) = scan(key, true) {
                assert!(matches!(flags, 0 | 2) && (1..=0x83).contains(&code));
                assert!(found.insert((flags, code)));
                assert_eq!(scan(key, false), Some([flags | 1, code]));
            }
        }
        assert_eq!(found.len(), 106);
        assert_eq!(scan(28, true), Some([0, 0x5a]));
        assert_eq!(scan(96, false), Some([3, 0x5a]));
        assert_eq!(scan(111, false), Some([3, 0x71]));
        assert_eq!(scan(u32::MAX, false), None);
    }

    #[test]
    fn failed_device_is_retired_and_the_other_still_gets_releases() {
        let (keys, rx) = UnixDatagram::pair().unwrap();
        let (tablet, mouse) = UnixDatagram::pair().unwrap();
        let mut input = Input::from_sockets(keys, tablet);
        mouse.set_nonblocking(true).unwrap();
        input.report([2, 4], 1, 0).unwrap();
        input.key(30, true).unwrap();
        drop(rx);
        assert!(input.key(30, false).is_err());
        assert!(input.keys.0.is_none());
        input.release().unwrap();
        for buttons in [1, 0] {
            let mut bytes = [0; 6];
            assert_eq!(mouse.recv(&mut bytes).unwrap(), 6);
            assert_eq!(bytes, [2, 0, 4, 0, buttons, 0]);
        }
    }

    #[test]
    fn focus_loss_releases_only_forwarded_keys_and_buttons() {
        let (keys, rx) = UnixDatagram::pair().unwrap();
        let (tablet, mouse) = UnixDatagram::pair().unwrap();
        let mut input = Input::from_sockets(keys, tablet);
        rx.set_nonblocking(true).unwrap();
        mouse.set_nonblocking(true).unwrap();
        assert!(!input.key(11, false).unwrap());
        assert!(input.key(30, true).unwrap());
        assert!(!input.key(30, true).unwrap());
        input.repeating = Some(30);
        input.send_repeat().unwrap();
        input.report([23, 45], 3, 0).unwrap();
        input.release().unwrap();
        input.send_repeat().unwrap();
        input.release().unwrap();
        for expected in [[0, 0x1c], [0, 0x1c], [1, 0x1c]] {
            let mut bytes = [0; 2];
            assert_eq!(rx.recv(&mut bytes).unwrap(), 2);
            assert_eq!(bytes, expected);
        }
        for buttons in [3, 0] {
            let mut bytes = [0; 6];
            assert_eq!(mouse.recv(&mut bytes).unwrap(), 6);
            assert_eq!(bytes, [23, 0, 45, 0, buttons, 0]);
        }
        for socket in [rx, mouse] {
            assert_eq!(
                socket.recv(&mut [0; 6]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }
}
