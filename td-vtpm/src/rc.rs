//! TPM 2.0 response codes (Part 2, "TPM_RC") and the position bits a
//! format-one code carries.

pub(crate) const SUCCESS: u32 = 0x000;
pub(crate) const BAD_TAG: u32 = 0x01e;

// Format zero.
pub(crate) const INITIALIZE: u32 = 0x100;
pub(crate) const FAILURE: u32 = 0x101;
pub(crate) const DISABLED: u32 = 0x120;
pub(crate) const AUTH_TYPE: u32 = 0x124;
pub(crate) const AUTH_MISSING: u32 = 0x125;
pub(crate) const PCR_CHANGED: u32 = 0x128;
pub(crate) const AUTH_UNAVAILABLE: u32 = 0x12f;
pub(crate) const COMMAND_SIZE: u32 = 0x142;
pub(crate) const COMMAND_CODE: u32 = 0x143;
pub(crate) const AUTHSIZE: u32 = 0x144;
pub(crate) const AUTH_CONTEXT: u32 = 0x145;

// Format zero warnings.
pub(crate) const CONTEXT_GAP: u32 = 0x901;
pub(crate) const OBJECT_MEMORY: u32 = 0x902;
pub(crate) const SESSION_MEMORY: u32 = 0x903;
pub(crate) const LOCALITY: u32 = 0x907;
/// A handle not loaded, plus its position from zero.
pub(crate) const REFERENCE_H0: u32 = 0x910;
/// A session not loaded, plus its position from zero.
pub(crate) const REFERENCE_S0: u32 = 0x918;
pub(crate) const LOCKOUT: u32 = 0x921;

// Format one, before a position is added.
pub(crate) const ATTRIBUTES: u32 = 0x082;
pub(crate) const HASH: u32 = 0x083;
pub(crate) const VALUE: u32 = 0x084;
pub(crate) const HIERARCHY: u32 = 0x085;
pub(crate) const TYPE: u32 = 0x08a;
pub(crate) const HANDLE: u32 = 0x08b;
pub(crate) const KDF: u32 = 0x08c;
pub(crate) const AUTH_FAIL: u32 = 0x08e;
pub(crate) const NONCE: u32 = 0x08f;
pub(crate) const SCHEME: u32 = 0x092;
pub(crate) const SIZE: u32 = 0x095;
pub(crate) const SYMMETRIC: u32 = 0x096;
pub(crate) const TAG: u32 = 0x097;
pub(crate) const INSUFFICIENT: u32 = 0x09a;
pub(crate) const SIGNATURE: u32 = 0x09b;
pub(crate) const KEY: u32 = 0x09c;
pub(crate) const POLICY_FAIL: u32 = 0x09d;
pub(crate) const INTEGRITY: u32 = 0x09f;
pub(crate) const TICKET: u32 = 0x0a1;
pub(crate) const BAD_AUTH: u32 = 0x0a2;
pub(crate) const POLICY_CC: u32 = 0x0a4;
pub(crate) const CURVE: u32 = 0x0a6;
pub(crate) const ECC_POINT: u32 = 0x0a7;

/// A format-one code about the `n`th handle, counting from 1.
pub(crate) fn handle(code: u32, n: usize) -> u32 {
    code | position(n)
}

/// A format-one code about the `n`th parameter, counting from 1.
pub(crate) fn parameter(code: u32, n: usize) -> u32 {
    code | 0x040 | position(n)
}

/// A format-one code about the `n`th session, counting from 1.
pub(crate) fn session(code: u32, n: usize) -> u32 {
    code | 0x800 | position(n)
}

fn position(n: usize) -> u32 {
    (n.min(7) as u32) << 8
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The codes td's clients type, as td-tpm and td-protector name them.
    #[test]
    fn positions_give_the_codes_tds_clients_name() {
        assert_eq!(session(AUTH_FAIL, 1), 0x98e);
        assert_eq!(session(BAD_AUTH, 1), 0x9a2);
        assert_eq!(parameter(VALUE, 1), 0x1c4);
        assert_eq!(handle(HIERARCHY, 1), 0x185);
        assert_eq!(parameter(0x09f, 1), 0x1df);
        assert_eq!(session(0x09d, 1), 0x99d);
    }
}
