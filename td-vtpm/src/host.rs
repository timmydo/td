//! td-vtpm on the host (td-vtpm/DESIGN.md, "On the host"): one TPM, the
//! host's entropy from `/dev/urandom` and a clock the caller advances, for
//! the in-process TPM oracles of td's crates.

use crate::{Environment, Tpm, RESPONSE_MAX, STATE_MAX, SU_CLEAR};
use std::fs::File;
use std::io::Read;

const STARTUP: u32 = 0x144;
const SHUTDOWN: u32 = 0x145;
const NO_SESSIONS: u16 = 0x8001;

/// Why the host could not run a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostError {
    /// The host's entropy could not be read.
    Entropy,
    /// The TPM's state did not save or restore.
    State,
    /// `Startup` or `Shutdown` answered this response code.
    Response(u32),
}

impl core::fmt::Display for HostError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Entropy => f.write_str("host entropy unavailable"),
            Self::State => f.write_str("TPM state did not save or restore"),
            Self::Response(code) => write!(f, "TPM answered {code:#x}"),
        }
    }
}

impl std::error::Error for HostError {}

struct Host {
    urandom: File,
    milliseconds: u64,
    /// A read of `/dev/urandom` failed. It stays set: the TPM may have
    /// drawn the zeros put in its place, so nothing it does after counts.
    failed: bool,
}

impl Environment for Host {
    fn random(&mut self, out: &mut [u8]) {
        if self.urandom.read_exact(out).is_err() {
            out.fill(0);
            self.failed = true;
        }
    }

    fn milliseconds(&mut self) -> u64 {
        self.milliseconds
    }
}

/// One TPM on the host. It is not shared: a caller that needs several
/// handles on one TPM holds it in its own `Rc<RefCell<_>>`.
pub struct Simulator {
    tpm: Tpm,
    host: Host,
}

impl Simulator {
    /// A newly manufactured TPM, started with `Startup(CLEAR)`.
    pub fn manufacture() -> Result<Self, HostError> {
        let urandom = File::open("/dev/urandom").map_err(|_| HostError::Entropy)?;
        let mut host = Host {
            urandom,
            milliseconds: 0,
            failed: false,
        };
        let tpm = Tpm::manufacture(&mut host);
        if host.failed {
            return Err(HostError::Entropy);
        }
        let mut simulator = Self { tpm, host };
        simulator.startup()?;
        Ok(simulator)
    }

    /// Runs one command at locality 0 and returns the response's length.
    /// Once the host's entropy has failed, that command and every later
    /// call are refused, the response discarded.
    pub fn execute(
        &mut self,
        command: &[u8],
        response: &mut [u8; RESPONSE_MAX],
    ) -> Result<usize, HostError> {
        if self.host.failed {
            return Err(HostError::Entropy);
        }
        let len = self.tpm.execute(&mut self.host, 0, command, response);
        if self.host.failed {
            return Err(HostError::Entropy);
        }
        Ok(len)
    }

    /// `TPM2_Shutdown(CLEAR)`, which makes the next `restart` orderly.
    pub fn shutdown(&mut self) -> Result<(), HostError> {
        self.startup_type(SHUTDOWN)
    }

    /// A power cycle: the TPM rebuilt from its non-volatile state and
    /// started with `Startup(CLEAR)`, its PCRs at reset. It is orderly only
    /// when `shutdown` was the last command.
    pub fn restart(&mut self) -> Result<(), HostError> {
        if self.host.failed {
            return Err(HostError::Entropy);
        }
        let mut state = [0; STATE_MAX];
        let len = self.tpm.save(&mut state).map_err(|_| HostError::State)?;
        let saved = state.get(..len).ok_or(HostError::State)?;
        self.tpm = Tpm::restore(saved).map_err(|_| HostError::State)?;
        self.startup()
    }

    /// Passes `milliseconds` of TPM time.
    pub fn advance(&mut self, milliseconds: u64) {
        self.host.milliseconds = self.host.milliseconds.saturating_add(milliseconds);
    }

    fn startup(&mut self) -> Result<(), HostError> {
        self.startup_type(STARTUP)
    }

    /// `Startup` or `Shutdown` with `TPM_SU_CLEAR`.
    fn startup_type(&mut self, code: u32) -> Result<(), HostError> {
        let [tag0, tag1] = NO_SESSIONS.to_be_bytes();
        let [code0, code1, code2, code3] = code.to_be_bytes();
        let [su0, su1] = SU_CLEAR.to_be_bytes();
        let command = [
            tag0, tag1, 0, 0, 0, 12, code0, code1, code2, code3, su0, su1,
        ];
        let mut response = [0; RESPONSE_MAX];
        let len = self.execute(&command, &mut response)?;
        let rc = response
            .get(6..10)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_be_bytes)
            .ok_or(HostError::Response(0))?;
        if rc != 0 || len != 10 {
            return Err(HostError::Response(rc));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing, clippy::unwrap_used)]

    use super::*;

    /// TPM2_PCR_Extend(PCR 7, SHA-256 = `byte`s) under a password session.
    fn extend(simulator: &mut Simulator, byte: u8) {
        let mut command = vec![0x80, 0x02, 0, 0, 0, 0, 0, 0, 0x01, 0x82, 0, 0, 0, 7];
        command.extend_from_slice(&[0, 0, 0, 9, 0x40, 0, 0, 9, 0, 0, 0, 0, 0]);
        command.extend_from_slice(&[0, 0, 0, 1, 0, 0x0b]);
        command.extend_from_slice(&[byte; 32]);
        let size = u32::try_from(command.len()).unwrap().to_be_bytes();
        command[2..6].copy_from_slice(&size);
        let mut response = [0; RESPONSE_MAX];
        let len = simulator.execute(&command, &mut response).unwrap();
        assert_eq!(&response[6..10], &[0; 4], "{:02x?}", &response[..len]);
    }

    /// TPM2_PCR_Read(PCR 7): the SHA-256 value.
    fn pcr7(simulator: &mut Simulator) -> [u8; 32] {
        let command = [
            0x80, 0x01, 0, 0, 0, 20, 0, 0, 0x01, 0x7e, 0, 0, 0, 1, 0, 0x0b, 3, 0x80, 0, 0,
        ];
        let mut response = [0; RESPONSE_MAX];
        let len = simulator.execute(&command, &mut response).unwrap();
        response[len - 32..len].try_into().unwrap()
    }

    #[test]
    fn a_simulator_starts_restarts_and_keeps_its_seeds() {
        let mut simulator = Simulator::manufacture().unwrap();
        // Started: a second Startup is TPM_RC_INITIALIZE.
        assert_eq!(simulator.startup(), Err(HostError::Response(0x100)));
        extend(&mut simulator, 7);
        assert_ne!(pcr7(&mut simulator), [0; 32]);
        let seed = simulator.tpm.persistent.storage_seed;
        // A non-orderly restart resets the PCRs and keeps the seeds.
        simulator.restart().unwrap();
        assert_eq!(pcr7(&mut simulator), [0; 32]);
        assert_eq!(simulator.tpm.persistent.storage_seed, seed);
        assert!(!simulator.tpm.previous_orderly);
        simulator.shutdown().unwrap();
        simulator.restart().unwrap();
        assert!(simulator.tpm.previous_orderly);
        // Another simulator is another TPM.
        let other = Simulator::manufacture().unwrap();
        assert_ne!(other.tpm.persistent.storage_seed, seed);
        simulator.advance(5);
        assert_eq!(simulator.host.milliseconds(), 5);
    }

    #[test]
    fn a_failed_entropy_read_refuses_every_later_call() {
        let mut simulator = Simulator::manufacture().unwrap();
        // Reading a directory fails; Startup after the restore draws a
        // context key from it.
        simulator.host.urandom = File::open("/").unwrap();
        assert_eq!(simulator.restart(), Err(HostError::Entropy));
        simulator.host.urandom = File::open("/dev/urandom").unwrap();
        let mut response = [0; RESPONSE_MAX];
        assert_eq!(
            simulator.execute(&[0x80, 0x01, 0, 0, 0, 10, 0, 0, 0x01, 0x7b], &mut response),
            Err(HostError::Entropy)
        );
        assert_eq!(simulator.restart(), Err(HostError::Entropy));
        assert_eq!(simulator.shutdown(), Err(HostError::Entropy));
    }
}
