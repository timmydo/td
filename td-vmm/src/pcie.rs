//! A single hotplug-capable PCIe root port with one downstream function.
use crate::virtio::store;
use std::io;

pub(super) const IRQ: u32 = 10;
const LINK_CHANGE_ENABLE: u16 = 1 << 12;
const ATTENTION: u16 = 1;
const POWER_OFF: u16 = 1 << 10;
const PRESENCE_CHANGED: u16 = 1 << 3;
const LINK_CHANGED: u16 = 1 << 8;
const PRESENCE: u16 = 1 << 6;

pub(super) struct Port {
    bus: [u8; 4],
    windows: [u8; 20],
    command: u16,
    control: u16,
    events: u16,
    present: bool,
    eject: bool,
}

impl Port {
    pub fn new() -> Self {
        Self {
            bus: [0, 1, 1, 0],
            windows: [0; 20],
            command: 0,
            control: POWER_OFF,
            events: 0,
            present: false,
            eject: false,
        }
    }

    pub fn set(&mut self, present: bool) {
        if present && !self.present {
            self.present = true;
            self.events |= PRESENCE_CHANGED;
            self.events |= if self.active() {
                LINK_CHANGED
            } else {
                ATTENTION
            };
        } else if !present && self.present && !self.eject {
            if self.active() {
                // The driver can finish outstanding requests before it powers off the slot.
                self.eject = true;
                self.events |= ATTENTION;
            } else {
                self.present = false;
                self.events |= PRESENCE_CHANGED;
            }
        }
    }

    pub fn active(&self) -> bool {
        self.present && self.control & POWER_OFF == 0
    }

    pub fn downstream(&self, function: u32) -> bool {
        let [_, secondary, subordinate, _] = self.bus;
        self.active()
            && secondary > 0
            && secondary <= subordinate
            && function == 0x8000_0000 | (u32::from(secondary) << 16)
    }

    /// The downstream BAR is 32-bit non-prefetchable memory.
    pub fn forwards(&self, addr: u64, len: usize) -> bool {
        let [_, _, _, _, b0, b1, l0, l1, ..] = self.windows;
        let base = u64::from(u16::from_le_bytes([b0, b1]) & 0xfff0) << 16;
        let limit = (u64::from(u16::from_le_bytes([l0, l1])) << 16) | 0xfffff;
        self.active()
            && self.command & 2 != 0
            && addr >= base
            && len
                .checked_sub(1)
                .and_then(|n| addr.checked_add(n as u64))
                .is_some_and(|end| end <= limit)
    }

    pub fn interrupt(&self) -> bool {
        self.command & 0x400 == 0 && self.event_pending()
    }

    fn event_pending(&self) -> bool {
        self.control & (1 << 5) != 0
            && (self.control & self.events & (ATTENTION | PRESENCE_CHANGED) != 0
                || (self.control & LINK_CHANGE_ENABLE != 0 && self.events & LINK_CHANGED != 0))
    }

    pub fn config(&mut self, offset: usize, data: &mut [u8], read: bool) -> io::Result<()> {
        if !read {
            let active = self.active();
            let mut command = self.command.to_le_bytes();
            let mut control = self.control.to_le_bytes();
            for (reg, &byte) in (offset..).zip(data.iter()) {
                match reg {
                    4..=5 => store(&mut command, reg - 4, &[byte])?,
                    0x18..=0x1b => store(&mut self.bus, reg - 0x18, &[byte])?,
                    0x1c..=0x2f => store(&mut self.windows, reg - 0x1c, &[byte])?,
                    0x58..=0x59 => store(&mut control, reg - 0x58, &[byte])?,
                    0x5a..=0x5b => self.events &= !(u16::from(byte) << ((reg - 0x5a) * 8)),
                    _ => (),
                }
            }
            self.command = u16::from_le_bytes(command) & 0x407;
            self.control = u16::from_le_bytes(control);
            if active != self.active() {
                self.events |= LINK_CHANGED;
                if self.eject && !self.active() {
                    self.present = false;
                    self.eject = false;
                    self.events |= PRESENCE_CHANGED;
                }
            }
            return Ok(());
        }
        let mut cfg = [0; 256];
        store(&mut cfg, 0, &0x000c_1b36u32.to_le_bytes())?;
        store(&mut cfg, 4, &self.command.to_le_bytes())?;
        store(
            &mut cfg,
            6,
            &(0x10 | (u16::from(self.event_pending()) << 3)).to_le_bytes(),
        )?;
        store(&mut cfg, 8, &[0, 0, 4, 6])?;
        store(&mut cfg, 14, &[1])?;
        store(&mut cfg, 0x18, &self.bus)?;
        store(&mut cfg, 0x1c, &self.windows)?;
        store(&mut cfg, 0x34, &[0x40])?;
        store(&mut cfg, 0x3c, &[IRQ as u8, 1])?;
        // Express v1 root port with slot, x1 link at 2.5 GT/s, DLL active reporting.
        store(&mut cfg, 0x40, &[0x10, 0, 0x41, 1])?;
        store(&mut cfg, 0x4c, &0x0010_0011u32.to_le_bytes())?;
        let link = if self.active() { 0x2011u16 } else { 0 };
        store(&mut cfg, 0x52, &link.to_le_bytes())?;
        // Attention button, power controller, hotplug, no command-completed event, slot 1.
        store(&mut cfg, 0x54, &0x000c_0043u32.to_le_bytes())?;
        store(&mut cfg, 0x58, &self.control.to_le_bytes())?;
        let state = self.events | if self.present { PRESENCE } else { 0 };
        store(&mut cfg, 0x5a, &state.to_le_bytes())?;
        if let Some(src) = cfg.get(offset..).and_then(|s| s.get(..data.len())) {
            data.copy_from_slice(src);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_driver_can_quiesce_the_card_before_power_off_and_enumerate_it_again() -> io::Result<()> {
        let mut p = Port::new();
        let control = ATTENTION | LINK_CHANGE_ENABLE | 0x20;
        let write = |p: &mut Port, offset, v: u16| p.config(offset, &mut v.to_le_bytes(), false);
        write(&mut p, 0x58, control | POWER_OFF)?;
        p.set(true);
        assert!(p.interrupt());
        assert!(!p.downstream(0x80010000));
        write(&mut p, 0x5a, u16::MAX)?;
        assert!(!p.interrupt());
        write(&mut p, 0x58, control)?;
        assert!(p.interrupt());
        assert!(p.downstream(0x80010000));
        assert!(!p.downstream(0x80010100));
        p.config(0x5b, &mut [1], false)?;
        assert!(!p.interrupt());
        p.set(false);
        assert!(p.interrupt());
        assert!(p.downstream(0x80010000));
        write(&mut p, 4, 0x400)?;
        assert!(!p.interrupt());
        write(&mut p, 4, 0)?;
        assert!(p.interrupt());
        write(&mut p, 0x58, control | POWER_OFF)?;
        assert!(!p.downstream(0x80010000));
        assert!(!p.present);
        write(&mut p, 0x5a, u16::MAX)?;
        p.set(true);
        assert!(p.interrupt());
        write(&mut p, 0x58, control)?;
        assert!(p.downstream(0x80010000));
        Ok(())
    }
}
