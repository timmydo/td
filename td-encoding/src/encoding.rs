//! td-encoding's code, which `lib.rs` re-exports. It carries no
//! crate-level attribute and names its heap types as `td_std::string` and
//! `td_std::vec`, so a crate built by a direct rustc can mount it as a
//! module by `#[path]` (td-luks, td-firstboot) when that crate has a
//! `td_std` (td-std/DESIGN.md, "Shape of a consumer"). The installer
//! also compiles this file as a crate root.

#![forbid(unsafe_code)]

use td_std::string::String;
use td_std::vec::Vec;

const HEX: &[u8; 16] = b"0123456789abcdef";
const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `bytes` as lowercase hexadecimal, two digits a byte.
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &byte in bytes {
        for digit in hex_pair(byte) {
            out.push(char::from(digit));
        }
    }
    out
}

fn hex_pair(byte: u8) -> [u8; 2] {
    [symbol(HEX, byte >> 4), symbol(HEX, byte & 15)]
}

/// Write lowercase hexadecimal into the output prefix. Short storage is untouched.
pub fn hex_into(bytes: &[u8], out: &mut [u8]) -> Option<usize> {
    let length = bytes.len().checked_mul(2)?;
    let output = out.get_mut(..length)?;
    for (pair, &byte) in output.as_chunks_mut::<2>().0.iter_mut().zip(bytes) {
        *pair = hex_pair(byte);
    }
    Some(length)
}

/// The bytes lowercase hexadecimal `text` spells, or `None` for an odd
/// length or any character outside `0-9a-f`: uppercase, whitespace and
/// signs included, so one value has one spelling.
pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    decoded_hex(text)?.collect()
}

pub(crate) fn decoded_hex(text: &str) -> Option<impl ExactSizeIterator<Item = Option<u8>> + '_> {
    Some(hex_pairs(text.as_bytes())?.iter().map(decode_pair))
}

/// Decode lowercase hexadecimal into the output prefix. Odd input lengths
/// and short buffers leave it untouched. An invalid digit can leave decoded
/// bytes before the error in the buffer.
pub fn from_hex_into(text: &[u8], out: &mut [u8]) -> Option<usize> {
    let pairs = hex_pairs(text)?;
    let output = out.get_mut(..pairs.len())?;
    for (slot, pair) in output.iter_mut().zip(pairs) {
        *slot = decode_pair(pair)?;
    }
    Some(output.len())
}

fn hex_pairs(text: &[u8]) -> Option<&[[u8; 2]]> {
    let (pairs, odd) = text.as_chunks::<2>();
    odd.is_empty().then_some(pairs)
}

fn decode_pair(&[high, low]: &[u8; 2]) -> Option<u8> {
    Some((nibble(high)? << 4) | nibble(low)?)
}

fn nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// The standard base64 encoding of `bytes`, padded.
pub fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3).saturating_mul(4));
    encode_base64(bytes, |symbol| out.push(char::from(symbol)));
    out
}

/// `base64(bytes)` written to the front of `out`, allocating nothing:
/// the length written, or `None`, writing nothing, when `out` is shorter
/// than the encoding.
pub fn base64_into(bytes: &[u8], out: &mut [u8]) -> Option<usize> {
    let length = bytes.len().div_ceil(3).checked_mul(4)?;
    let mut slots = out.get_mut(..length)?.iter_mut();
    encode_base64(bytes, |symbol| {
        if let Some(slot) = slots.next() {
            *slot = symbol;
        }
    });
    Some(length)
}

/// Every symbol of the padded standard base64 of `bytes`, in order.
fn encode_base64(bytes: &[u8], mut emit: impl FnMut(u8)) {
    for chunk in bytes.chunks(3) {
        let a = chunk.first().copied().unwrap_or(0);
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        let sextets = [
            a >> 2,
            ((a & 3) << 4) | (b >> 4),
            ((b & 15) << 2) | (c >> 6),
            c & 63,
        ];
        // A chunk of n bytes carries n + 1 sextets; padding fills the rest.
        for (index, sextet) in sextets.into_iter().enumerate() {
            emit(if index > chunk.len() {
                b'='
            } else {
                symbol(BASE64, sextet)
            });
        }
    }
}

/// The bytes the standard padded base64 `text` spells, or `None` for any
/// other spelling: a length not a multiple of four, padding missing,
/// misplaced or past two, a symbol outside the standard alphabet
/// (whitespace and the URL-safe `-_` included), or bits the padding drops
/// that are not zero, so one value has one spelling.
pub fn from_base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((text.len() / 4).saturating_mul(3));
    decode_base64(text.as_bytes(), |bytes| {
        out.extend_from_slice(bytes);
        Some(())
    })?;
    Some(out)
}

/// `from_base64(text)` written to the front of `out`, allocating nothing:
/// the length written, or `None` for any spelling `from_base64` refuses
/// or an `out` too short for the bytes. After `None`, what `out` holds is
/// unspecified.
pub fn from_base64_into(text: &[u8], out: &mut [u8]) -> Option<usize> {
    let mut used = 0usize;
    decode_base64(text, |bytes| {
        let end = used.checked_add(bytes.len())?;
        out.get_mut(used..end)?.copy_from_slice(bytes);
        used = end;
        Some(())
    })?;
    Some(used)
}

/// Every one to three bytes padded standard base64 `text` spells, in order,
/// or `None` at the first wrong spelling or the first `None` of `emit`.
fn decode_base64(text: &[u8], mut emit: impl FnMut(&[u8]) -> Option<()>) -> Option<()> {
    let (quads, rest) = text.as_chunks::<4>();
    if !rest.is_empty() {
        return None;
    }
    for (index, quad) in quads.iter().enumerate() {
        let pad = quad.iter().rev().take_while(|&&byte| byte == b'=').count();
        if pad > 2 || (pad > 0 && index + 1 != quads.len()) {
            return None;
        }
        let mut value = 0u32;
        for (at, &byte) in quad.iter().enumerate() {
            let sextet = if at < 4 - pad { sextet(byte)? } else { 0 };
            value = (value << 6) | u32::from(sextet);
        }
        // Padding stands for bytes not there; the bits it covers are zero.
        if value & ((1u32 << (8 * pad)) - 1) != 0 {
            return None;
        }
        emit(value.to_be_bytes().get(1..4 - pad)?)?;
    }
    Some(())
}

fn sextet(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn symbol(alphabet: &[u8], value: u8) -> u8 {
    alphabet.get(usize::from(value)).copied().unwrap_or(b'?')
}
