//! Bounds-checked little-endian field access for the on-disk formats.

/// `N` bytes at `at`, or `None` past the end.
pub(crate) fn array<const N: usize>(buf: &[u8], at: usize) -> Option<[u8; N]> {
    buf.get(at..at.checked_add(N)?)?.try_into().ok()
}

pub(crate) fn u16_at(buf: &[u8], at: usize) -> Option<u16> {
    array(buf, at).map(u16::from_le_bytes)
}

pub(crate) fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    array(buf, at).map(u32::from_le_bytes)
}

pub(crate) fn u64_at(buf: &[u8], at: usize) -> Option<u64> {
    array(buf, at).map(u64::from_le_bytes)
}

/// Copy `bytes` to `at`; `None`, writing nothing, if it does not fit.
pub(crate) fn put(buf: &mut [u8], at: usize, bytes: &[u8]) -> Option<()> {
    buf.get_mut(at..at.checked_add(bytes.len())?)?
        .copy_from_slice(bytes);
    Some(())
}

pub(crate) fn put_u16(buf: &mut [u8], at: usize, v: u16) -> Option<()> {
    put(buf, at, &v.to_le_bytes())
}

pub(crate) fn put_u32(buf: &mut [u8], at: usize, v: u32) -> Option<()> {
    put(buf, at, &v.to_le_bytes())
}

pub(crate) fn put_u64(buf: &mut [u8], at: usize, v: u64) -> Option<()> {
    put(buf, at, &v.to_le_bytes())
}
