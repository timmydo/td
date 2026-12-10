//! TPM2_GetCapability (Part 3, 30.2) over what this TPM implements.

use crate::pcr::{SELECT, SHA256};
use crate::wire::{Reader, Writer};
use crate::{rc, Tpm, COMMANDS, COMMAND_MAX, DIGEST, PCRS, RESPONSE_MAX};

const ALGS: u32 = 0;
const HANDLES: u32 = 1;
const COMMANDS_CAP: u32 = 2;
const PP_COMMANDS: u32 = 3;
const AUDIT_COMMANDS: u32 = 4;
const PCRS_CAP: u32 = 5;
const TPM_PROPERTIES: u32 = 6;
const PCR_PROPERTIES: u32 = 7;
const ECC_CURVES: u32 = 8;
const AUTH_POLICIES: u32 = 9;

/// The most entries one response lists; a caller asks again for more.
const LIST_MAX: usize = 64;

/// TPMA_ALGORITHM's `hash` bit.
const ALG_HASH: u32 = 1 << 2;
const ALGORITHMS: &[(u16, u32)] = &[(SHA256, ALG_HASH)];

/// Permanent handles this TPM answers to, in order.
pub(crate) const PERMANENT: &[u32] = &[
    crate::OWNER,
    crate::NULL,
    crate::PASSWORD,
    crate::LOCKOUT,
    crate::ENDORSEMENT,
    crate::PLATFORM,
    crate::PLATFORM_NV,
];

pub(crate) fn run(tpm: &Tpm, params: &mut Reader<'_>, out: &mut Writer<'_>) -> Result<(), u32> {
    let capability = params.u32().ok_or(rc::parameter(rc::INSUFFICIENT, 1))?;
    let property = params.u32().ok_or(rc::parameter(rc::INSUFFICIENT, 2))?;
    let count = params.u32().ok_or(rc::parameter(rc::INSUFFICIENT, 3))?;
    if !params.is_empty() {
        return Err(rc::parameter(rc::SIZE, 3));
    }
    let wanted = (count as usize).min(LIST_MAX);
    let fail = rc::FAILURE;
    // moreData is patched once the list is known.
    let more_at = out.len();
    out.u8(0).ok_or(fail)?;
    out.u32(capability).ok_or(fail)?;
    let more = match capability {
        ALGS => {
            let from = u16::try_from(property).unwrap_or(u16::MAX);
            list(
                out,
                wanted,
                ALGORITHMS.iter().filter(|(alg, _)| *alg >= from),
                |out, (alg, bits)| {
                    out.u16(*alg)?;
                    out.u32(*bits)
                },
            )?
        }
        HANDLES => {
            let kind = property >> 24;
            match kind {
                0x00 => list(out, wanted, property..PCRS as u32, |out, h| out.u32(h))?,
                0x40 => list(
                    out,
                    wanted,
                    PERMANENT.iter().filter(|h| **h >= property),
                    |out, h| out.u32(*h),
                )?,
                0x01 | 0x02 | 0x03 | 0x80 | 0x81 => {
                    list(out, wanted, core::iter::empty::<u32>(), |out, h| out.u32(h))?
                }
                _ => return Err(rc::parameter(rc::VALUE, 2)),
            }
        }
        COMMANDS_CAP => list(
            out,
            wanted,
            COMMANDS.iter().filter(|command| command.code >= property),
            |out, command| out.u32(command.attributes()),
        )?,
        PP_COMMANDS | AUDIT_COMMANDS | PCR_PROPERTIES | ECC_CURVES | AUTH_POLICIES => {
            out.u32(0).ok_or(fail)?;
            false
        }
        PCRS_CAP => {
            out.u32(1).ok_or(fail)?;
            out.u16(SHA256).ok_or(fail)?;
            out.u8(SELECT).ok_or(fail)?;
            out.bytes(&[0xff; SELECT as usize]).ok_or(fail)?;
            false
        }
        TPM_PROPERTIES => list(
            out,
            wanted,
            PROPERTIES.iter().filter(|(id, _)| *id >= property),
            |out, (id, value)| {
                out.u32(*id)?;
                out.u32(resolve(tpm, *value))
            },
        )?,
        _ => return Err(rc::parameter(rc::VALUE, 1)),
    };
    if more {
        out.put_u8(more_at, 1).ok_or(fail)?;
    }
    Ok(())
}

/// Writes a count and up to `wanted` entries, returning whether more remain.
fn list<T>(
    out: &mut Writer<'_>,
    wanted: usize,
    mut entries: impl Iterator<Item = T>,
    mut write: impl FnMut(&mut Writer<'_>, T) -> Option<()>,
) -> Result<bool, u32> {
    let fail = rc::FAILURE;
    let count_at = out.len();
    out.u32(0).ok_or(fail)?;
    let mut count = 0u32;
    for entry in entries.by_ref().take(wanted) {
        write(out, entry).ok_or(fail)?;
        count += 1;
    }
    out.put_u32(count_at, count).ok_or(fail)?;
    Ok(entries.next().is_some())
}

const fn chars(text: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*text)
}

/// A property's value: fixed, or read from the TPM's state.
#[derive(Clone, Copy)]
enum Value {
    Fixed(u32),
    Permanent,
    StartupClear,
    Failed,
    MaxTries,
    Recovery,
    LockoutRecovery,
}

/// Every TPM property, in increasing order of its identifier.
const PROPERTIES: &[(u32, Value)] = &[
    (0x100, Value::Fixed(chars(b"2.0\0"))), // PT_FAMILY_INDICATOR
    (0x101, Value::Fixed(0)),               // PT_LEVEL
    (0x102, Value::Fixed(159)),             // PT_REVISION: Library 1.59
    (0x103, Value::Fixed(306)),             // PT_DAY_OF_YEAR of that revision
    (0x104, Value::Fixed(2019)),            // PT_YEAR
    (0x105, Value::Fixed(chars(b"TDV\0"))), // PT_MANUFACTURER
    (0x106, Value::Fixed(chars(b"td-v"))),  // PT_VENDOR_STRING_1..4
    (0x107, Value::Fixed(chars(b"tpm\0"))),
    (0x108, Value::Fixed(0)),
    (0x109, Value::Fixed(0)),
    (0x10a, Value::Fixed(1)),           // PT_VENDOR_TPM_TYPE
    (0x10b, Value::Fixed(0x0001_0000)), // PT_FIRMWARE_VERSION_1
    (0x10c, Value::Fixed(0)),
    (0x10d, Value::Fixed(1024)),                  // PT_INPUT_BUFFER
    (0x10e, Value::Fixed(3)),                     // PT_HR_TRANSIENT_MIN
    (0x10f, Value::Fixed(0)),                     // PT_HR_PERSISTENT_MIN
    (0x110, Value::Fixed(3)),                     // PT_HR_LOADED_MIN
    (0x111, Value::Fixed(64)),                    // PT_ACTIVE_SESSIONS_MAX
    (0x112, Value::Fixed(PCRS as u32)),           // PT_PCR_COUNT
    (0x113, Value::Fixed(SELECT as u32)),         // PT_PCR_SELECT_MIN
    (0x114, Value::Fixed(0xffff)),                // PT_CONTEXT_GAP_MAX
    (0x116, Value::Fixed(0)),                     // PT_NV_COUNTERS_MAX
    (0x117, Value::Fixed(0)),                     // PT_NV_INDEX_MAX
    (0x118, Value::Fixed(0)),                     // PT_MEMORY
    (0x119, Value::Fixed(0)),                     // PT_CLOCK_UPDATE
    (0x11a, Value::Fixed(SHA256 as u32)),         // PT_CONTEXT_HASH
    (0x11b, Value::Fixed(0x0006)),                // PT_CONTEXT_SYM: AES
    (0x11c, Value::Fixed(128)),                   // PT_CONTEXT_SYM_SIZE
    (0x11d, Value::Fixed(0)),                     // PT_ORDERLY_COUNT
    (0x11e, Value::Fixed(COMMAND_MAX as u32)),    // PT_MAX_COMMAND_SIZE
    (0x11f, Value::Fixed(RESPONSE_MAX as u32)),   // PT_MAX_RESPONSE_SIZE
    (0x120, Value::Fixed(DIGEST as u32)),         // PT_MAX_DIGEST
    (0x129, Value::Fixed(COMMANDS.len() as u32)), // PT_TOTAL_COMMANDS
    (0x12a, Value::Fixed(COMMANDS.len() as u32)), // PT_LIBRARY_COMMANDS
    (0x12b, Value::Fixed(0)),                     // PT_VENDOR_COMMANDS
    (0x200, Value::Permanent),
    (0x201, Value::StartupClear),
    (0x202, Value::Fixed(0)), // PT_HR_NV_INDEX
    (0x203, Value::Fixed(0)), // PT_HR_LOADED
    (0x204, Value::Fixed(3)), // PT_HR_LOADED_AVAIL
    (0x207, Value::Fixed(3)), // PT_HR_TRANSIENT_AVAIL
    (0x208, Value::Fixed(0)), // PT_HR_PERSISTENT
    (0x20e, Value::Failed),
    (0x20f, Value::MaxTries),
    (0x210, Value::Recovery),
    (0x211, Value::LockoutRecovery),
];

fn resolve(tpm: &Tpm, value: Value) -> u32 {
    let state = &tpm.persistent;
    let dictionary = state.dictionary;
    match value {
        Value::Fixed(value) => value,
        Value::Permanent => {
            // tpmGeneratedEPS, and the three authorizations set and inLockout.
            let mut permanent = 1 << 10;
            for (bit, set) in [
                (0, !state.owner_auth.value().is_empty()),
                (1, !state.endorsement_auth.value().is_empty()),
                (2, !state.lockout_auth.value().is_empty()),
                (9, dictionary.in_lockout()),
            ] {
                if set {
                    permanent |= 1 << bit;
                }
            }
            permanent
        }
        // `orderly` reports how the previous power cycle ended.
        Value::StartupClear => u32::from(tpm.enables) | (u32::from(tpm.previous_orderly) << 31),
        Value::Failed => dictionary.failed,
        Value::MaxTries => dictionary.max,
        Value::Recovery => dictionary.recovery,
        Value::LockoutRecovery => dictionary.lockout_recovery,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties_and_algorithms_are_in_increasing_order() {
        assert!(PROPERTIES
            .windows(2)
            .all(|pair| matches!(pair, [a, b] if a.0 < b.0)));
        assert!(ALGORITHMS
            .windows(2)
            .all(|pair| matches!(pair, [a, b] if a.0 < b.0)));
        assert!(PERMANENT
            .windows(2)
            .all(|pair| matches!(pair, [a, b] if a < b)));
    }
}
