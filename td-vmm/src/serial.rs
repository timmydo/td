//! COM1 with an optional host input stream; COM2 decodes the same
//! registers by port offset (`Uart` matches `port & 7`).
use std::io::{self, Write};

/// The monitor's exit status when it cuts power at a console line.
pub(super) const CUT_EXIT: i32 = 3;
const CUT_TARGET_BYTES: usize = 255;
const CUT_LINE_BYTES: usize = 1024;

/// A COM1 line the monitor cuts power on (`--cut-at`): set once a line
/// holding `target` ends with its newline. A line longer than
/// `CUT_LINE_BYTES` never matches.
pub(super) struct Cut {
    target: [u8; CUT_TARGET_BYTES],
    target_len: usize,
    line: [u8; CUT_LINE_BYTES],
    len: usize,
    overflow: bool,
    hit: bool,
}

impl Cut {
    /// `None` for an empty target, one longer than 255 bytes, or one
    /// holding a line break.
    pub(super) fn new(target: &[u8]) -> Option<Self> {
        if target.is_empty() || target.iter().any(|b| matches!(b, b'\n' | b'\r')) {
            return None;
        }
        let mut cut = Self {
            target: [0; CUT_TARGET_BYTES],
            target_len: target.len(),
            line: [0; CUT_LINE_BYTES],
            len: 0,
            overflow: false,
            hit: false,
        };
        cut.target.get_mut(..target.len())?.copy_from_slice(target);
        Some(cut)
    }

    fn feed(&mut self, byte: u8) {
        if byte != b'\n' {
            match self.line.get_mut(self.len) {
                Some(slot) => {
                    *slot = byte;
                    self.len += 1;
                }
                None => self.overflow = true,
            }
            return;
        }
        let line = self.line.get(..self.len).unwrap_or_default();
        let target = self.target.get(..self.target_len).unwrap_or_default();
        if !self.overflow && !target.is_empty() && line.windows(target.len()).any(|w| w == target) {
            self.hit = true;
        }
        self.len = 0;
        self.overflow = false;
    }
}

/// The console writer, feeding each transmitted byte to the cut.
struct Scan<'a, W> {
    out: &'a mut W,
    cut: &'a mut Option<Cut>,
}

impl<W: Write> Write for Scan<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.out.write(buf)?;
        if let Some(cut) = self.cut.as_mut() {
            for byte in buf.get(..written).unwrap_or_default() {
                cut.feed(*byte);
            }
        }
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}
#[derive(Default)]
pub(super) struct Uart {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scratch: u8,
    dll: u8,
    dlm: u8,
    thre: bool,
    fifo: bool,
    trigger: u8,
    receive: [u8; 16],
    received: usize,
}
impl Uart {
    pub(super) fn irq(&self) -> bool {
        self.mcr & 8 != 0
            && ((self.thre && self.ier & 2 != 0) || (self.received != 0 && self.ier & 1 != 0))
    }
    pub(super) fn read(&mut self, port: u16) -> u8 {
        match port & 7 {
            0 if self.lcr & 128 != 0 => self.dll,
            1 if self.lcr & 128 != 0 => self.dlm,
            0 if self.received != 0 => {
                let [byte, ..] = self.receive;
                self.receive.rotate_left(1);
                self.received -= 1;
                byte
            }
            1 => self.ier,
            2 => {
                let id = if self.ier & 1 != 0 && self.received != 0 {
                    if self.fifo && self.received < usize::from(self.trigger) {
                        12
                    } else {
                        4
                    }
                } else if self.thre && self.ier & 2 != 0 {
                    self.thre = false;
                    2
                } else {
                    1
                };
                id | if self.fifo { 0xc0 } else { 0 }
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => 0x60 | u8::from(self.received != 0),
            6 if self.mcr & 16 != 0 => {
                ((self.mcr & 2) << 3)
                    | ((self.mcr & 1) << 5)
                    | ((self.mcr & 4) << 4)
                    | ((self.mcr & 8) << 4)
            }
            6 => 0xb0,
            7 => self.scratch,
            _ => 0,
        }
    }
    pub(super) fn write(&mut self, port: u16, value: u8, out: &mut impl Write) -> io::Result<()> {
        match port & 7 {
            0 if self.lcr & 128 != 0 => self.dll = value,
            1 if self.lcr & 128 != 0 => self.dlm = value,
            0 => {
                out.write_all(&[value])?;
                self.thre = true;
            }
            1 => {
                if self.ier & 2 == 0 && value & 2 != 0 {
                    self.thre = true;
                }
                self.ier = value & 15;
            }
            2 => {
                let enable = value & 1 != 0;
                if enable != self.fifo || value & 2 != 0 {
                    self.received = 0;
                }
                self.fifo = enable;
                self.trigger = match value >> 6 {
                    0 => 1,
                    1 => 4,
                    2 => 8,
                    _ => 14,
                };
            }
            3 => self.lcr = value,
            4 => self.mcr = value,
            7 => self.scratch = value,
            _ => {}
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Port {
    uart: std::sync::Mutex<Uart>,
    space: std::sync::Condvar,
    /// COM2, present only as the caller's side file: transmit only, and
    /// reached only during serialized vCPU exits.
    side: std::sync::Mutex<Option<(Uart, std::fs::File)>>,
    /// The COM1 line to cut power on, matched under the COM1 lock.
    cut: std::sync::Mutex<Option<Cut>>,
}
impl Port {
    pub(super) fn new(side: Option<std::fs::File>, cut: Option<Cut>) -> Self {
        Self {
            side: std::sync::Mutex::new(side.map(|file| (Uart::default(), file))),
            cut: std::sync::Mutex::new(cut),
            ..Self::default()
        }
    }
    /// Whether COM1 has transmitted the end of the line to cut power on.
    pub(super) fn cut(&self) -> io::Result<bool> {
        let cut = self
            .cut
            .lock()
            .map_err(|_| crate::invalid("serial cut lock poisoned"))?;
        Ok(cut.as_ref().is_some_and(|cut| cut.hit))
    }
    fn lock(&self) -> io::Result<std::sync::MutexGuard<'_, Uart>> {
        self.uart
            .lock()
            .map_err(|_| crate::invalid("serial lock poisoned"))
    }
    /// A COM2 register access: each transmitted byte is appended to the
    /// side file before this returns. Without one, nothing answers.
    pub(super) fn side(
        &self,
        port: u16,
        read: bool,
        value: &mut u8,
        line: impl FnOnce(bool) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut side = self
            .side
            .lock()
            .map_err(|_| crate::invalid("side serial lock poisoned"))?;
        let Some((uart, file)) = side.as_mut() else {
            return Ok(());
        };
        if read {
            *value = uart.read(port);
        } else {
            uart.write(port, *value, file)?;
        }
        line(uart.irq())
    }
    pub(super) fn port(
        &self,
        port: u16,
        read: bool,
        value: &mut u8,
        console: &mut impl Write,
        line: impl FnOnce(bool) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut uart = self.lock()?;
        let before = uart.received;
        if read {
            *value = uart.read(port);
        } else {
            let mut cut = self
                .cut
                .lock()
                .map_err(|_| crate::invalid("serial cut lock poisoned"))?;
            let mut scan = Scan {
                out: console,
                cut: &mut cut,
            };
            uart.write(port, *value, &mut scan)?;
        }
        if uart.received < before {
            self.space.notify_one();
        }
        line(uart.irq())
    }
    pub(super) fn listen(
        &self,
        socket: std::os::unix::net::UnixDatagram,
        stopped: &std::sync::atomic::AtomicBool,
        mut line: impl FnMut(bool) -> io::Result<()>,
    ) -> io::Result<()> {
        use std::sync::atomic::Ordering;
        let mut packet = [0; 4097];
        while !stopped.load(Ordering::Acquire) {
            let mut input = crate::receive_input(&socket, &mut packet)?;
            if input.is_empty() {
                continue;
            }
            let mut uart = self.lock()?;
            while !input.is_empty() && !stopped.load(Ordering::Acquire) {
                let cap = if uart.fifo { uart.receive.len() } else { 1 };
                let count = cap.saturating_sub(uart.received).min(input.len());
                if count == 0 {
                    (uart, _) = self
                        .space
                        .wait_timeout(uart, crate::INPUT_WAIT)
                        .map_err(|_| crate::invalid("serial lock poisoned"))?;
                    continue;
                }
                let (bytes, rest) = input
                    .split_at_checked(count)
                    .ok_or_else(|| crate::invalid("serial input bounds"))?;
                let start = uart.received;
                uart.receive
                    .get_mut(start..start + count)
                    .ok_or_else(|| crate::invalid("serial receive bounds"))?
                    .copy_from_slice(bytes);
                uart.received += count;
                input = rest;
                line(uart.irq())?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn received_data_precedes_transmitter_irq_and_fifo_reset_discards_it() -> io::Result<()> {
        let mut uart = Uart::default();
        let mut output = io::sink();
        uart.write(0x3fc, 8, &mut output)?;
        uart.write(0x3f9, 3, &mut output)?;
        uart.write(0x3fa, 0xc1, &mut output)?;
        uart.receive
            .get_mut(..2)
            .ok_or_else(|| crate::invalid("short FIFO"))?
            .copy_from_slice(b"ab");
        uart.received = 2;
        assert!(uart.irq());
        assert_eq!(uart.read(0x3fa), 0xcc);
        assert_eq!(uart.read(0x3fd), 0x61);
        uart.write(0x3fb, 0x80, &mut output)?;
        uart.write(0x3f8, 12, &mut output)?;
        assert_eq!(uart.read(0x3f8), 12);
        uart.write(0x3fb, 3, &mut output)?;
        assert_eq!(uart.read(0x3f8), b'a');
        assert!(uart.irq());
        uart.write(0x3fa, 3, &mut output)?;
        assert_eq!(uart.read(0x3fd), 0x60);
        assert_eq!(uart.read(0x3fa), 0xc2);
        assert!(!uart.irq());
        Ok(())
    }

    #[test]
    fn a_cut_lands_on_the_newline_ending_a_line_that_holds_its_target() -> io::Result<()> {
        assert!(Cut::new(b"").is_none());
        assert!(Cut::new(b"a\nb").is_none());
        assert!(Cut::new(b"a\rb").is_none());
        assert!(Cut::new(&[b'x'; CUT_TARGET_BYTES + 1]).is_none());
        let port = Port::new(None, Cut::new(b"step 2/6"));
        let mut console = Vec::new();
        let mut send = |bytes: &[u8]| -> io::Result<()> {
            for byte in bytes {
                let mut value = *byte;
                port.port(0x3f8, false, &mut value, &mut console, |_| Ok(()))?;
            }
            Ok(())
        };
        send(b"td-boot: transition step 1/6: keyslot 1 tested\r\n")?;
        send(b"td-boot: transition step 2/6: keyslot 2 added")?;
        assert!(!port.cut()?, "not before the line ends");
        send(b"\r\n")?;
        assert!(port.cut()?);
        assert!(console.ends_with(b"keyslot 2 added\r\n"));

        let long = Port::new(None, Cut::new(b"marker"));
        let mut sink = io::sink();
        for byte in [b'x'; CUT_LINE_BYTES].iter().chain(b"marker\n") {
            let mut value = *byte;
            long.port(0x3f8, false, &mut value, &mut sink, |_| Ok(()))?;
        }
        assert!(!long.cut()?, "an overflowed line never matches");
        for byte in b"marker\n" {
            let mut value = *byte;
            long.port(0x3f8, false, &mut value, &mut sink, |_| Ok(()))?;
        }
        assert!(long.cut()?, "the next whole line does");
        Ok(())
    }

    #[test]
    fn com2_decodes_the_same_registers_at_its_own_base() -> io::Result<()> {
        let mut uart = Uart::default();
        let mut output = Vec::new();
        uart.write(0x2ff, 0x5a, &mut output)?;
        assert_eq!(uart.read(0x2ff), 0x5a);
        uart.write(0x2fb, 0x80, &mut output)?;
        uart.write(0x2f8, 1, &mut output)?;
        assert_eq!(uart.read(0x2f8), 1);
        uart.write(0x2fb, 3, &mut output)?;
        uart.write(0x2fc, 8, &mut output)?;
        uart.write(0x2f9, 2, &mut output)?;
        assert!(uart.irq());
        for byte in b"42" {
            uart.write(0x2f8, *byte, &mut output)?;
        }
        assert_eq!(output, b"42");
        assert_eq!(uart.read(0x2fd), 0x60);
        Ok(())
    }
}
