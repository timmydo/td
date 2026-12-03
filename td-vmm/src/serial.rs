//! COM1 with an optional host input stream paced by the guest receiver.
use std::io::{self, Write};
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
        match port - 0x3f8 {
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
        match port - 0x3f8 {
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
}
impl Port {
    fn lock(&self) -> io::Result<std::sync::MutexGuard<'_, Uart>> {
        self.uart
            .lock()
            .map_err(|_| crate::invalid("serial lock poisoned"))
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
            uart.write(port, *value, console)?;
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
}
