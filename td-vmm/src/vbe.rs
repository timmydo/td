//! Port-based VBE linear framebuffer for the pinned x86 firmware's GOP driver.
use crate::screen::{Mode, MAX_WIDTH, RESERVATION};
use std::sync::atomic::Ordering;

pub(super) struct Card {
    low_end: usize,
    command: u16,
    bar: u32,
    index: u16,
    regs: [u16; 10],
    pub(super) mode: Mode,
}

impl Card {
    pub(super) fn new(mode: Mode, low_end: usize) -> Self {
        Self {
            low_end,
            command: 0,
            bar: 0,
            index: 0,
            regs: [0xb0c5, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            mode,
        }
    }

    pub(super) fn address(&self) -> Option<u32> {
        // Only the PCI window below the IOAPIC, away from RAM, ROM and the APICs.
        (self.command & 2 != 0
            && self.bar as usize >= self.low_end
            && self.bar as usize <= 0xfec0_0000 - RESERVATION)
            .then_some(self.bar)
    }

    fn publish_mode(&self) {
        let [_, x, y, bpp, enabled, bank, stride, _, dx, dy] = self.regs;
        let valid = self.address().is_some()
            && enabled & 0x41 == 0x41
            && bpp == 32
            && x != 0
            && y != 0
            && usize::from(x) <= MAX_WIDTH
            && usize::from(y) <= RESERVATION / 4 / usize::from(x)
            && stride == x
            && bank == 0
            && dx == 0
            && dy == 0;
        self.mode.store(
            if valid {
                (u32::from(x) << 16) | u32::from(y)
            } else {
                0
            },
            Ordering::Release,
        );
    }

    pub(super) fn config(&mut self, offset: usize, word: &mut [u8], read: bool) {
        if read {
            let mut config = [0u8; 256];
            config[..4].copy_from_slice(&0x1111_1234u32.to_le_bytes());
            config[4..6].copy_from_slice(&self.command.to_le_bytes());
            config[11] = 3;
            config[16..20].copy_from_slice(&(self.bar | 8).to_le_bytes());
            if let Some(data) = config.get(offset..).and_then(|b| b.get(..word.len())) {
                word.copy_from_slice(data);
            }
        } else {
            match (offset, word) {
                (4, [a, b, ..]) => self.command = u16::from_le_bytes([*a, *b]) & 7,
                (4, [a]) => self.command = u16::from(*a) & 7,
                (16, [a, b, c, d]) => {
                    self.bar = u32::from_le_bytes([*a, *b, *c, *d]) & !(RESERVATION as u32 - 1);
                }
                _ => return,
            }
            self.publish_mode();
        }
    }

    pub(super) fn port(&mut self, port: u16, word: &mut [u8], read: bool) {
        let [a, b] = word else { return };
        if self.command & 1 == 0 {
            return;
        }
        match (port, read) {
            (0x1ce, false) => self.index = u16::from_le_bytes([*a, *b]),
            // OVMF uses the word-aligned data alias.
            (0x1cf | 0x1d0, true) => {
                let value = if self.index == 10 {
                    (RESERVATION >> 16) as u16
                } else {
                    self.regs.get(usize::from(self.index)).copied().unwrap_or(0)
                };
                [*a, *b] = value.to_le_bytes();
            }
            (0x1cf | 0x1d0, false) if self.index != 0 => {
                if let Some(reg) = self.regs.get_mut(usize::from(self.index)) {
                    *reg = u16::from_le_bytes([*a, *b]);
                }
                self.publish_mode();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aperture_and_mode_follow_the_pci_command_and_vbe_registers(
    ) -> Result<(), td_alloc::BudgetError> {
        let mode = Mode::new(
            &td_alloc::Budget::with_reservation_limit(1024, 1)?,
            std::sync::atomic::AtomicU32::new(0),
        )?;
        let mut card = Card::new(mode.try_clone()?, 3 << 30);
        card.config(4, &mut 3u16.to_le_bytes(), false);
        for addr in [0u32, 0x80000000, 0xfec00000, u32::MAX] {
            card.config(16, &mut addr.to_le_bytes(), false);
            assert_eq!(card.address(), None);
        }
        card.config(16, &mut 0xc0000000u32.to_le_bytes(), false);
        assert_eq!(card.address(), Some(0xc0000000));
        let write = |card: &mut Card, index: u16, value: u16| {
            card.port(0x1ce, &mut index.to_le_bytes(), false);
            card.port(0x1d0, &mut value.to_le_bytes(), false);
        };
        for (index, value) in [(1, 1280), (2, 800), (3, 32), (6, 1280), (4, 0x41)] {
            write(&mut card, index, value);
        }
        assert_eq!(mode.load(Ordering::Acquire), 1280 << 16 | 800);
        write(&mut card, 2, u16::MAX);
        assert_eq!(mode.load(Ordering::Acquire), 0);
        write(&mut card, 2, 800);
        card.config(4, &mut 1u16.to_le_bytes(), false);
        assert_eq!(card.address(), None);
        assert_eq!(mode.load(Ordering::Acquire), 0);
        Ok(())
    }
}
