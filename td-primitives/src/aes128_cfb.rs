//! AES-128 in full-block cipher feedback (SP 800-38A 6.3, with s = 128), as TPM 2.0
//! encrypts a session's first parameter (Part 1, "CFB mode"). A message that ends
//! inside a block takes as much of the last keystream block as it needs. It runs on
//! `aes_gcm`'s AES, whichever engine the CPU selects, one block at a time, since each
//! block's input is the ciphertext before it. This is the mode alone; a block API
//! stays absent.

use crate::aes_gcm::AesGcm;
use crate::ct;

pub const KEY_LEN: usize = 16;
pub const IV_LEN: usize = 16;

const BLOCK: usize = 16;

/// Encrypt `data` where it lies.
pub fn encrypt(key: &[u8; KEY_LEN], iv: &[u8; IV_LEN], data: &mut [u8]) {
    run(&AesGcm::new_128(key), iv, data, true);
}

/// Decrypt `data` where it lies. CFB has no tag: a flipped ciphertext bit flips the
/// same plaintext bit and garbles the block after it, and the caller authenticates.
pub fn decrypt(key: &[u8; KEY_LEN], iv: &[u8; IV_LEN], data: &mut [u8]) {
    run(&AesGcm::new_128(key), iv, data, false);
}

fn run(cipher: &AesGcm, iv: &[u8; IV_LEN], data: &mut [u8], encrypt: bool) {
    let mut feedback = *iv;
    for chunk in data.chunks_mut(BLOCK) {
        let mut pad = cipher.encrypt_block(&feedback);
        for ((byte, mask), next) in chunk.iter_mut().zip(&pad).zip(feedback.iter_mut()) {
            let input = *byte;
            *byte ^= mask;
            *next = if encrypt { *byte } else { input };
        }
        ct::zero(&mut pad);
    }
    ct::zero(&mut feedback);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing, clippy::unwrap_used)]
    use super::{decrypt, encrypt, run};
    use crate::aes_gcm::tests::engines;
    use crate::test_corpus::{expand, hex, EDGE_LENGTHS};

    // SP 800-38A F.3.13 (CFB128-AES128.Encrypt) and F.3.14 (.Decrypt).
    const KEY: &str = "2b7e151628aed2a6abf7158809cf4f3c";
    const IV: &str = "000102030405060708090a0b0c0d0e0f";
    const PLAIN: &str = "6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51\
                         30c81c46a35ce411e5fbc1191a0a52eff69f2445df4f9b17ad2b417be66c3710";
    const CIPHER: &str = "3b3fd92eb72dad20333449f8e83cfb4ac8a64537a0b3a93fcde3cdad9f1ce58b\
                          26751f67a3cbb140b1808cf187a4f4dfc04b05357c5d1c0eeac4c66f9ff7f2e6";

    fn key() -> [u8; 16] {
        hex(KEY).try_into().unwrap()
    }

    fn iv() -> [u8; 16] {
        hex(IV).try_into().unwrap()
    }

    #[test]
    fn every_backend_answers_sp_800_38a() {
        for cipher in engines(&key()) {
            let mut data = hex(PLAIN);
            run(&cipher, &iv(), &mut data, true);
            assert_eq!(data, hex(CIPHER));
            run(&cipher, &iv(), &mut data, false);
            assert_eq!(data, hex(PLAIN));
        }
        let mut data = hex(PLAIN);
        encrypt(&key(), &iv(), &mut data);
        assert_eq!(data, hex(CIPHER));
        decrypt(&key(), &iv(), &mut data);
        assert_eq!(data, hex(PLAIN));
    }

    /// td-tpm's session vectors (`td-tpm/tests/session_vectors.txt`, rows
    /// `cfb_command_key` with `cfb_command` and `cfb_response_key` with
    /// `cfb_response`, over `cfb_plain`): a TPM parameter's key and IV, the
    /// 32 bytes KDFa gives, under other keys than NIST's and ending 5 bytes
    /// into a block. `session_vectors.py` made them with a standard-library
    /// table AES whose CFB first reproduces SP 800-38A, and td-fido's
    /// `fido_aes::cfb_encrypt` answers them in td-tpm's tests, so the two
    /// implementations agree on them. 2 rows, copied: a regeneration of
    /// that file must be copied here too.
    const TPM_ROWS: &[(&str, &str)] = &[
        (
            "959d15b6903d07743c8d614ae850d440a565d5a78b047d403182163f8a098a85",
            "30ae460a46221ea20aec71960930986c07cbf5ba17dbba829f5ea0d355c0b79c2b8291f0",
        ),
        (
            "4b1c99e2c3264d7f463e0de6e63af3e9b85fa94f57abefc16d3e4194f4c7c741",
            "978e232b8e0a75c925c81ff06e26c1e4dfba66b9d9faedcdb76610d6224c73ce91b53ab9",
        ),
    ];
    const TPM_PLAIN: &str =
        "49c0834f3d1bd4488706edaf237074da93b12a7eb535ffb6d7441f06f43e564b7461696c";

    #[test]
    fn every_backend_answers_td_tpm_s_session_vectors() {
        for (derived, expected) in TPM_ROWS {
            let derived = hex(derived);
            let (key, iv) = derived.split_at(16);
            let (key, iv): ([u8; 16], [u8; 16]) = (key.try_into().unwrap(), iv.try_into().unwrap());
            for cipher in engines(&key) {
                let mut data = hex(TPM_PLAIN);
                run(&cipher, &iv, &mut data, true);
                assert_eq!(data, hex(expected));
                run(&cipher, &iv, &mut data, false);
                assert_eq!(data, hex(TPM_PLAIN));
            }
        }
    }

    /// A message ending inside a block is the full ciphertext's prefix, on every
    /// backend and at the crate's edge lengths.
    #[test]
    fn partial_blocks_are_prefixes_and_round_trip() {
        let mut lengths = EDGE_LENGTHS.to_vec();
        lengths.extend(0..=64);
        let cipher_text = hex(CIPHER);
        let plain = hex(PLAIN);
        for length in 0..=plain.len() {
            let mut data = plain[..length].to_vec();
            encrypt(&key(), &iv(), &mut data);
            assert_eq!(data, cipher_text[..length], "{length}");
        }
        for cipher in engines(&key()) {
            for &length in &lengths {
                let message = expand(length as u64, length);
                let mut data = message.clone();
                run(&cipher, &iv(), &mut data, true);
                let mut whole = message.clone();
                encrypt(&key(), &iv(), &mut whole);
                assert_eq!(data, whole, "{length}");
                run(&cipher, &iv(), &mut data, false);
                assert_eq!(data, message, "{length}");
            }
        }
    }

    /// Feedback is the ciphertext: a flipped ciphertext bit flips that plaintext bit
    /// and garbles the next block, and the block after that decrypts unchanged.
    #[test]
    fn a_flipped_bit_reaches_one_bit_and_the_next_block() {
        let mut data = hex(CIPHER);
        data[3] ^= 0x10;
        decrypt(&key(), &iv(), &mut data);
        let plain = hex(PLAIN);
        assert_eq!(data[3], plain[3] ^ 0x10);
        assert_eq!(data[..3], plain[..3]);
        assert_eq!(data[4..16], plain[4..16]);
        assert_ne!(data[16..32], plain[16..32]);
        assert_eq!(data[32..], plain[32..]);
    }
}
