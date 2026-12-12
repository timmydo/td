//! The TPM 2.0 FIFO (TIS 1.3) register interface of the PC Client
//! Platform TPM Profile: five 4 KiB locality windows from 0xfed40000.
//! Commands execute synchronously when the guest sets tpmGo, so the
//! interface never reports a busy TPM and raises no interrupt.

use std::io;

pub(super) const BASE: u64 = 0xfed4_0000;
pub(super) const SIZE: u64 = 0x5000;
const LOCALITIES: u8 = 5;
/// The largest command or response either side accepts.
pub(super) const BUFFER: usize = 4096;
/// Bytes the guest may move per burst.
const BURST: u16 = 64;

const ACCESS: u64 = 0x00;
const INT_ENABLE: u64 = 0x08;
const INT_VECTOR: u64 = 0x0c;
const INT_STATUS: u64 = 0x10;
const INTF_CAPABILITY: u64 = 0x14;
const STS: u64 = 0x18;
const DATA_FIFO: u64 = 0x24;
const INTERFACE_ID: u64 = 0x30;
const DID_VID: u64 = 0xf00;
const RID: u64 = 0xf04;

const ACCESS_VALID: u8 = 0x80;
const ACCESS_ACTIVE: u8 = 0x20;
const ACCESS_SEIZE: u8 = 0x08;
const ACCESS_REQUEST: u8 = 0x02;
/// No locality-4 measurement has reset the TPM's established state.
const ACCESS_NOT_ESTABLISHED: u8 = 0x01;

const STS_VALID: u32 = 0x80;
const STS_READY: u32 = 0x40;
const STS_GO: u32 = 0x20;
const STS_DATA: u32 = 0x10;
const STS_EXPECT: u32 = 0x08;
const STS_SELF_TEST_DONE: u32 = 0x04;
const STS_RETRY: u32 = 0x02;
/// TPM family 2.0 in bits 26 and 27.
const STS_FAMILY_2: u32 = 1 << 26;

/// Interface 1.3 for TPM 2.0, 64-byte transfers, no interrupts.
const CAPABILITY: u32 = (3 << 28) | (3 << 9);
/// Interface type 0xf: the TIS 1.3 FIFO, not CRB or PTP FIFO.
const INTERFACE: u32 = 0xf;
/// Vendor 0x7464 ("td"), device 1.
const IDENTITY: u32 = 0x0001_7464;

/// A TPM that executes one marshalled command.
pub(super) trait Backend {
    /// Writes the response for `command` from `locality` into `response`
    /// and returns its length; an error stops the machine.
    fn execute(
        &mut self,
        locality: u8,
        command: &[u8],
        response: &mut [u8; BUFFER],
    ) -> io::Result<usize>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Idle,
    Ready,
    Reception,
    Completion,
}

pub(super) struct Tis<B> {
    backend: B,
    active: Option<u8>,
    state: State,
    buffer: [u8; BUFFER],
    /// Command bytes received, or response bytes available.
    len: usize,
    /// Response bytes the guest has read.
    read: usize,
    int_enable: u32,
    int_vector: u8,
}

impl<B: Backend> Tis<B> {
    pub(super) fn new(backend: B) -> Self {
        Self {
            backend,
            active: None,
            state: State::Idle,
            buffer: [0; BUFFER],
            len: 0,
            read: 0,
            int_enable: 0,
            int_vector: 0,
        }
    }

    #[cfg(test)]
    fn backend(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Handles a guest access within the five locality windows; other
    /// addresses are not the TPM's.
    pub(super) fn access(&mut self, addr: u64, data: &mut [u8], write: bool) -> io::Result<()> {
        let Some(offset) = addr.checked_sub(BASE).filter(|offset| *offset < SIZE) else {
            return Ok(());
        };
        let locality = (offset >> 12) as u8;
        let register = offset & 0xfff;
        if !write {
            data.fill(0xff);
        }
        match register {
            ACCESS => {
                if let [value] = data {
                    self.access_register(locality, value, write);
                }
            }
            STS..=0x1b => self.status(locality, register - STS, data, write)?,
            DATA_FIFO..=0x27 => self.fifo(locality, data, write),
            _ if write => match register {
                INT_ENABLE => self.int_enable = word(data, self.int_enable),
                INT_VECTOR => self.int_vector = data.first().copied().unwrap_or(0),
                _ => {}
            },
            _ => {
                let value = match register {
                    INT_ENABLE => self.int_enable,
                    INT_VECTOR => u32::from(self.int_vector),
                    INT_STATUS => 0,
                    INTF_CAPABILITY => CAPABILITY,
                    INTERFACE_ID => INTERFACE,
                    DID_VID => IDENTITY,
                    RID => 1,
                    _ => return Ok(()),
                };
                let bytes = value.to_le_bytes();
                for (byte, value) in data.iter_mut().zip(bytes) {
                    *byte = value;
                }
            }
        }
        Ok(())
    }

    fn access_register(&mut self, locality: u8, value: &mut u8, write: bool) {
        if locality >= LOCALITIES {
            return;
        }
        if !write {
            *value = ACCESS_VALID | ACCESS_NOT_ESTABLISHED;
            if self.active == Some(locality) {
                *value |= ACCESS_ACTIVE;
            }
            return;
        }
        if *value & ACCESS_ACTIVE != 0 && self.active == Some(locality) {
            // Relinquishing abandons any command in progress.
            self.active = None;
            self.state = State::Idle;
            self.len = 0;
        } else if *value & (ACCESS_REQUEST | ACCESS_SEIZE) != 0 && self.active.is_none() {
            self.active = Some(locality);
        }
    }

    fn status(&mut self, locality: u8, at: u64, data: &mut [u8], write: bool) -> io::Result<()> {
        if self.active != Some(locality) {
            return Ok(());
        }
        if write {
            // Only the first byte carries commands; the rest are read-only.
            if at == 0 {
                if let Some(value) = data.first().copied() {
                    self.command(u32::from(value))?;
                }
            }
            return Ok(());
        }
        let value = self.status_value().to_le_bytes();
        for (index, byte) in data.iter_mut().enumerate() {
            let position = usize::try_from(at)
                .unwrap_or(usize::MAX)
                .saturating_add(index);
            *byte = value.get(position).copied().unwrap_or(0xff);
        }
        Ok(())
    }

    fn status_value(&self) -> u32 {
        let mut value = STS_VALID | STS_SELF_TEST_DONE | STS_FAMILY_2;
        let burst = match self.state {
            State::Idle => 0,
            State::Ready => {
                value |= STS_READY;
                BURST
            }
            State::Reception => {
                if self.expecting() {
                    value |= STS_EXPECT;
                }
                BURST
            }
            State::Completion => {
                let left = self.len.saturating_sub(self.read);
                if left > 0 {
                    value |= STS_DATA;
                }
                u16::try_from(left).unwrap_or(BURST).min(BURST)
            }
        };
        value | (u32::from(burst) << 8)
    }

    fn command(&mut self, value: u32) -> io::Result<()> {
        if value & STS_READY != 0 {
            self.state = State::Ready;
            self.len = 0;
            self.read = 0;
        } else if value & STS_GO != 0 && self.state == State::Reception {
            if !self.expecting() && self.expected().is_some() {
                self.execute()?;
            }
        } else if value & STS_RETRY != 0 && self.state == State::Completion {
            self.read = 0;
        }
        Ok(())
    }

    /// Whether the command still wants bytes: its header has not arrived,
    /// or the header's size exceeds what arrived and the buffer has room.
    /// A size below the header's or beyond the buffer is the TPM's to
    /// refuse, so go then runs whatever arrived.
    fn expecting(&self) -> bool {
        self.len < BUFFER && self.expected().is_none_or(|total| self.len < total)
    }

    /// The command's length from its header, once the header is in.
    fn expected(&self) -> Option<usize> {
        let size = self.buffer.get(2..6)?;
        if self.len < 6 {
            return None;
        }
        usize::try_from(u32::from_be_bytes(size.try_into().ok()?)).ok()
    }

    fn execute(&mut self) -> io::Result<()> {
        let Some(locality) = self.active else {
            return Ok(());
        };
        let mut response = [0; BUFFER];
        let command = self.buffer.get(..self.len).unwrap_or_default();
        let len = self
            .backend
            .execute(locality, command, &mut response)?
            .min(BUFFER);
        self.buffer = response;
        self.len = len;
        self.read = 0;
        self.state = State::Completion;
        Ok(())
    }

    fn fifo(&mut self, locality: u8, data: &mut [u8], write: bool) {
        if self.active != Some(locality) {
            return;
        }
        if write {
            if self.state == State::Ready {
                self.state = State::Reception;
            }
            if self.state != State::Reception {
                return;
            }
            for byte in data.iter() {
                // Bytes beyond the header's size or the buffer are dropped.
                if self.expected().is_some_and(|total| self.len >= total) {
                    break;
                }
                let Some(slot) = self.buffer.get_mut(self.len) else {
                    break;
                };
                *slot = *byte;
                self.len += 1;
            }
            return;
        }
        if self.state != State::Completion {
            return;
        }
        for byte in data.iter_mut() {
            match self.buffer.get(self.read).filter(|_| self.read < self.len) {
                Some(value) => {
                    *byte = *value;
                    self.read += 1;
                }
                None => break,
            }
        }
    }
}

/// Merges a little-endian write of up to four bytes into `old`.
fn word(data: &[u8], old: u32) -> u32 {
    let mut bytes = old.to_le_bytes();
    for (byte, value) in bytes.iter_mut().zip(data) {
        *byte = *value;
    }
    u32::from_le_bytes(bytes)
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Echoes each command with its first byte replaced by the locality.
    #[derive(Default)]
    struct Echo {
        commands: Vec<(u8, Vec<u8>)>,
    }

    impl Backend for Echo {
        fn execute(
            &mut self,
            locality: u8,
            command: &[u8],
            response: &mut [u8; BUFFER],
        ) -> io::Result<usize> {
            self.commands.push((locality, command.to_vec()));
            response[..command.len()].copy_from_slice(command);
            response[0] = locality;
            Ok(command.len())
        }
    }

    fn read(tis: &mut Tis<Echo>, register: u64, len: usize) -> Vec<u8> {
        let mut data = vec![0; len];
        tis.access(BASE + register, &mut data, false).unwrap();
        data
    }

    fn write(tis: &mut Tis<Echo>, register: u64, data: &[u8]) {
        tis.access(BASE + register, &mut data.to_vec(), true)
            .unwrap();
    }

    fn sts(tis: &mut Tis<Echo>) -> u32 {
        u32::from_le_bytes(read(tis, STS, 4).try_into().unwrap())
    }

    fn command(len: u32) -> Vec<u8> {
        let mut bytes = vec![0x80, 0x01];
        bytes.extend_from_slice(&len.to_be_bytes());
        bytes.resize(len as usize, 0xa5);
        bytes
    }

    #[test]
    fn a_locality_must_be_granted_before_its_registers_answer() {
        let mut tis = Tis::new(Echo::default());
        assert_eq!(read(&mut tis, ACCESS, 1), [0x81]);
        assert_eq!(read(&mut tis, STS, 4), [0xff; 4]);
        write(&mut tis, ACCESS, &[ACCESS_REQUEST]);
        assert_eq!(read(&mut tis, ACCESS, 1), [0xa1]);
        // Another locality is refused while locality 0 is active.
        tis.access(BASE + 0x2000, &mut [ACCESS_REQUEST], true)
            .unwrap();
        let mut access = [0];
        tis.access(BASE + 0x2000, &mut access, false).unwrap();
        assert_eq!(access, [0x81]);
        write(&mut tis, ACCESS, &[ACCESS_ACTIVE]);
        assert_eq!(read(&mut tis, ACCESS, 1), [0x81]);
        tis.access(BASE + 0x2000, &mut [ACCESS_REQUEST], true)
            .unwrap();
        tis.access(BASE + 0x2000, &mut access, false).unwrap();
        assert_eq!(access, [0xa1]);
    }

    #[test]
    fn identity_registers_describe_a_tis_tpm_2() {
        let mut tis = Tis::new(Echo::default());
        assert_eq!(read(&mut tis, INTERFACE_ID, 4), 0xfu32.to_le_bytes());
        assert_eq!(read(&mut tis, DID_VID, 4), IDENTITY.to_le_bytes());
        assert_eq!(read(&mut tis, RID, 1), [1]);
        assert_eq!(read(&mut tis, INTF_CAPABILITY, 4), CAPABILITY.to_le_bytes());
        write(&mut tis, INT_ENABLE, &[1, 2, 3, 0x80]);
        assert_eq!(read(&mut tis, INT_ENABLE, 4), [1, 2, 3, 0x80]);
        assert_eq!(read(&mut tis, INT_STATUS, 4), [0; 4]);
        assert_eq!(read(&mut tis, 0x40, 4), [0xff; 4]);
    }

    #[test]
    fn a_command_moves_through_ready_reception_execution_and_completion() {
        let mut tis = Tis::new(Echo::default());
        write(&mut tis, ACCESS, &[ACCESS_REQUEST]);
        assert_eq!(sts(&mut tis) & 0xff, STS_VALID | STS_SELF_TEST_DONE);
        assert_eq!(sts(&mut tis) >> 26 & 3, 1);
        write(&mut tis, STS, &[STS_READY as u8]);
        assert_eq!(sts(&mut tis) & STS_READY, STS_READY);
        assert_eq!(sts(&mut tis) >> 8 & 0xffff, u32::from(BURST));
        let bytes = command(100);
        write(&mut tis, DATA_FIFO, &bytes[..4]);
        assert_ne!(sts(&mut tis) & STS_EXPECT, 0);
        // Go before the whole command has arrived does nothing.
        write(&mut tis, STS, &[STS_GO as u8]);
        assert!(tis.backend().commands.is_empty());
        for chunk in bytes[4..].chunks(3) {
            write(&mut tis, DATA_FIFO, chunk);
        }
        assert_eq!(sts(&mut tis) & STS_EXPECT, 0);
        write(&mut tis, DATA_FIFO, &[0xee]);
        write(&mut tis, STS, &[STS_GO as u8]);
        assert_eq!(tis.backend().commands, [(0, bytes.clone())]);
        let status = sts(&mut tis);
        assert_ne!(status & STS_DATA, 0);
        assert_eq!(status >> 8 & 0xffff, u32::from(BURST));
        let mut response = read(&mut tis, DATA_FIFO, 4);
        while sts(&mut tis) & STS_DATA != 0 {
            response.extend(read(&mut tis, DATA_FIFO, 1));
        }
        assert_eq!(response.len(), 100);
        assert_eq!(&response[1..], &bytes[1..]);
        // Retry replays the response; ready discards it.
        write(&mut tis, STS, &[STS_RETRY as u8]);
        assert_eq!(read(&mut tis, DATA_FIFO, 2), [0, 0x01]);
        write(&mut tis, STS, &[STS_READY as u8]);
        assert_eq!(sts(&mut tis) & (STS_DATA | STS_READY), STS_READY);
        assert_eq!(read(&mut tis, DATA_FIFO, 1), [0xff]);
    }

    #[test]
    fn malformed_sizes_reach_the_tpm_and_inactive_localities_go_nowhere() {
        let mut tis = Tis::new(Echo::default());
        tis.access(BASE + 0x3000, &mut [ACCESS_REQUEST], true)
            .unwrap();
        write(&mut tis, STS, &[STS_READY as u8]);
        write(&mut tis, DATA_FIFO, &command(10));
        let locality = BASE + 0x3000;
        tis.access(locality + STS, &mut [STS_READY as u8], true)
            .unwrap();
        let huge = command(u32::try_from(BUFFER).unwrap() + 1);
        for chunk in huge.chunks(64) {
            tis.access(locality + DATA_FIFO, &mut chunk.to_vec(), true)
                .unwrap();
        }
        tis.access(locality + STS, &mut [STS_GO as u8], true)
            .unwrap();
        assert_eq!(tis.backend().commands, [(3, huge[..BUFFER].to_vec())]);
        // A header smaller than itself runs as soon as the header is in.
        tis.access(locality + STS, &mut [STS_READY as u8], true)
            .unwrap();
        tis.access(locality + DATA_FIFO, &mut [0x80, 1, 0, 0, 0, 2, 9, 9], true)
            .unwrap();
        tis.access(locality + STS, &mut [STS_GO as u8], true)
            .unwrap();
        assert_eq!(tis.backend().commands[1], (3, vec![0x80, 1, 0, 0, 0, 2]));
        tis.access(locality + STS, &mut [STS_READY as u8], true)
            .unwrap();
        tis.access(locality + DATA_FIFO, &mut command(12), true)
            .unwrap();
        tis.access(locality + STS, &mut [STS_GO as u8], true)
            .unwrap();
        assert_eq!(tis.backend().commands[2], (3, command(12)));
        // Outside the five windows nothing answers.
        let mut beyond = [0u8; 4];
        tis.access(BASE + SIZE, &mut beyond, false).unwrap();
        assert_eq!(beyond, [0; 4]);
    }
}
