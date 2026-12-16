//! Blob data stays in the script heap. These private calls convert
//! strings and copy bytes without reading any page-visible properties.
use super::dom::check;
use td_alloc::BudgetString;
use td_js::{Binding, BindingError, Host, Reply, StrView, Termination};

const MAX_BLOB: usize = 4 << 20;
const LIMIT: BindingError = BindingError::Range("Blob too large");

pub(super) fn call<'a>(
    host: &mut dyn Host,
    call: &mut Binding<'_>,
    out: &'a mut BudgetString,
) -> Result<Reply<'a>, BindingError> {
    let op = call.text(1)?;
    let is = |name: &[u8]| op.same(StrView::Latin1(name));
    if is(b"limit") {
        return Ok(Reply::Number(MAX_BLOB as f64));
    }
    if is(b"size") {
        return Ok(call
            .buffer_source(2)?
            .map_or(Reply::Null, |bytes| Reply::Number(bytes.len() as f64)));
    }
    if is(b"prefix") {
        let left = (call.number(3)? as usize).min(MAX_BLOB);
        let read = prefix(host, call.text(2)?, left)?;
        call.charge(read);
        return Ok(Reply::Number(f64::from(read)));
    }
    if is(b"encode") {
        let native = call.number(3)? == 1.0;
        let bound = (call.number(4)? as usize).min(MAX_BLOB);
        let mut size = 0usize;
        encode(host, call.text(2)?, native, |s| {
            size += s.len();
            if size > bound {
                return Err(LIMIT);
            }
            Ok(())
        })?;
        let mut bytes = call.byte_storage(size)?;
        encode(host, call.text(2)?, native, |s| {
            bytes
                .try_extend_from_slice(s.as_bytes())
                .map_err(Termination::from)?;
            Ok(())
        })?;
        return Ok(Reply::ArrayBuffer(bytes));
    }
    if is(b"copy") {
        let offset = call.number(3)? as usize;
        let len = call.number(4)? as usize;
        if len > MAX_BLOB {
            return Err(LIMIT);
        }
        let mut bytes = call.byte_storage(len)?;
        let source = call
            .buffer_source(2)?
            .and_then(|s| s.get(offset..))
            .and_then(|s| s.get(..len))
            .ok_or(BindingError::Range("Invalid byte range"))?;
        copy(host, source, &mut bytes)?;
        return Ok(Reply::ArrayBuffer(bytes));
    }
    let base64 = is(b"base64");
    if base64 || is(b"binary") {
        let source = call
            .buffer_source(2)?
            .ok_or(BindingError::Type("Expected bytes"))?;
        let len = source.len();
        if len > MAX_BLOB {
            return Err(LIMIT);
        }
        let size = reader_size(host, source, base64)?;
        call.charge((len + size) as u32);
        prepare(call, out, size)?;
        let bytes = call
            .buffer_source(2)?
            .ok_or(Termination::Fault(td_js::Fault::Corrupt))?;
        reader_write(host, bytes, base64, out)?;
        return Ok(Reply::Text(out));
    }
    let decoder = is(b"utf8");
    if decoder || is(b"text") {
        let fatal = decoder && call.number(3)? == 1.0;
        let strip = !decoder || call.number(4)? == 1.0;
        let bytes = call
            .buffer_source(2)?
            .ok_or(BindingError::Type("Expected bytes"))?;
        if bytes.len() > MAX_BLOB {
            return Err(LIMIT);
        }
        let len = bytes.len();
        // Malformed input can expand threefold. Size the conversion
        // before admitting it to avoid a second charge during growth.
        let mut size = 0;
        let measured = decode(host, bytes, strip, fatal, |text| {
            size += text.len();
            Ok(())
        });
        call.charge((2 * len) as u32);
        measured?;
        prepare(call, out, size)?;
        let source = call
            .buffer_source(2)?
            .ok_or(Termination::Fault(td_js::Fault::Corrupt))?;
        decode(host, source, strip, fatal, |text| {
            out.push_str_within_capacity(text)?;
            Ok(())
        })?;
        return Ok(Reply::Text(out));
    }
    Err(BindingError::Type("Invalid Blob operation"))
}

fn reader_size(host: &mut dyn Host, source: &[u8], base64: bool) -> Result<usize, Termination> {
    let len = source.len();
    let mut size = len.div_ceil(3) * 4;
    if !base64 {
        size = len;
        for part in source.chunks(4096) {
            check(host)?;
            size += part.iter().filter(|&&b| b >= 128).count();
        }
    }
    Ok(size)
}

fn reader_write(
    host: &mut dyn Host,
    bytes: &[u8],
    base64: bool,
    out: &mut BudgetString,
) -> Result<(), Termination> {
    if base64 {
        // Every non-final window ends on a complete three-byte group.
        let mut block = [0; 4096];
        for part in bytes.chunks(3072) {
            check(host)?;
            let bad = Termination::Fault(td_js::Fault::Corrupt);
            let count = td_encoding::base64_into(part, &mut block).ok_or(bad)?;
            let text = core::str::from_utf8(block.get(..count).ok_or(bad)?).map_err(|_| bad)?;
            out.push_str_within_capacity(text)?;
        }
    } else {
        let mut buf = [0; 4];
        for part in bytes.chunks(4096) {
            check(host)?;
            for &b in part {
                out.push_str_within_capacity(char::from(b).encode_utf8(&mut buf))?;
            }
        }
    }
    Ok(())
}

// The GC cannot reclaim scratch still owned by the host.
fn prepare(
    call: &mut Binding<'_>,
    out: &mut BudgetString,
    size: usize,
) -> Result<(), BindingError> {
    if out.capacity() < size {
        *out = BudgetString::new(out.budget()).map_err(Termination::from)?;
        *out = call.text_storage(size)?;
    } else {
        out.clear();
    }
    Ok(())
}

// Count UTF-16 units through the last scalar that fits as UTF-8.
fn prefix(host: &mut dyn Host, input: StrView<'_>, mut left: usize) -> Result<u32, Termination> {
    let mut read = 0u32;
    for (i, scalar) in char::decode_utf16(input.units()).enumerate() {
        if i % 1024 == 0 {
            check(host)?
        }
        let scalar = scalar.unwrap_or(char::REPLACEMENT_CHARACTER);
        let Some(remaining) = left.checked_sub(scalar.len_utf8()) else {
            break;
        };
        left = remaining;
        read += scalar.len_utf16() as u32;
    }
    Ok(read)
}

fn copy(
    host: &mut dyn Host,
    input: &[u8],
    out: &mut td_alloc::BudgetVec<u8>,
) -> Result<(), Termination> {
    for piece in input.chunks(4096) {
        check(host)?;
        out.try_extend_from_slice(piece)?;
    }
    Ok(())
}

fn encode(
    host: &mut dyn Host,
    input: StrView<'_>,
    native: bool,
    mut append: impl FnMut(&str) -> Result<(), BindingError>,
) -> Result<(), BindingError> {
    let mut cr = false;
    let mut buf = [0; 4];
    for (i, c) in char::decode_utf16(input.units()).enumerate() {
        if i % 1024 == 0 {
            check(host)?;
        }
        let mut c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
        if native {
            let skip = cr && c == '\n';
            cr = c == '\r';
            if skip {
                continue;
            }
            if cr {
                c = '\n';
            }
        }
        append(c.encode_utf8(&mut buf))?;
    }
    Ok(())
}

// Never split a well-formed scalar across polling windows. A malformed
// subsequence still produces one replacement per decoding error.
fn decode(
    host: &mut dyn Host,
    bytes: &[u8],
    strip: bool,
    fatal: bool,
    mut append: impl FnMut(&str) -> Result<(), Termination>,
) -> Result<(), BindingError> {
    let mut rest = if strip {
        bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
    } else {
        bytes
    };
    while !rest.is_empty() {
        check(host)?;
        let mut n = rest.len().min(4096);
        for at in (n.saturating_sub(3)..=n).rev() {
            if !rest.get(at).is_some_and(|b| b & 0xc0 == 0x80) {
                n = at;
                break;
            }
        }
        let (window, tail) = rest
            .split_at_checked(n)
            .ok_or(Termination::Fault(td_js::Fault::Bound))?;
        for chunk in window.utf8_chunks() {
            append(chunk.valid())?;
            if !chunk.invalid().is_empty() {
                if fatal {
                    return Err(BindingError::Type("Invalid UTF-8"));
                }
                append("\u{fffd}")?;
            }
        }
        rest = tail;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Interrupt {
        polls: u64,
        cancel: bool,
    }

    impl Host for Interrupt {
        fn allow_compile_strings(&self) -> bool {
            false
        }
        fn random_u64(&mut self) -> u64 {
            0
        }
        fn print(&mut self, _: StrView<'_>) {}
        fn wall_time_ms(&mut self) -> i64 {
            0
        }
        fn now(&mut self) -> u64 {
            self.polls += 1;
            self.polls
        }
        fn deadline(&self) -> Option<u64> {
            Some(2)
        }
        fn cancelled(&self) -> bool {
            self.cancel && self.polls > 0
        }
    }

    #[test]
    fn repeated_polling_of_long_parts() -> Result<(), td_alloc::BudgetError> {
        let buf = [b'a'; 4097];
        let budget = td_alloc::Budget::new(16384)?;
        for (cancel, error) in [
            (true, Termination::Cancelled),
            (false, Termination::Deadline),
        ] {
            let start = || Interrupt { polls: 0, cancel };
            let mut out = td_alloc::BudgetVec::with_capacity(&budget, buf.len())?;
            assert_eq!(copy(&mut start(), &buf, &mut out), Err(error));
            assert_eq!(out.len(), 4096);
            assert_eq!(reader_size(&mut start(), &buf, false), Err(error));
            for base64 in [false, true] {
                let mut text = td_alloc::BudgetString::with_capacity(&budget, 8192)?;
                assert_eq!(
                    reader_write(&mut start(), &buf, base64, &mut text),
                    Err(error)
                );
                assert_eq!(text.len(), 4096);
            }
            assert_eq!(
                prefix(&mut start(), StrView::Latin1(&buf), buf.len()),
                Err(error)
            );
            assert!(matches!(
                decode(&mut start(), &buf, true, false, |_| Ok(())),
                Err(BindingError::Terminate(e)) if e == error
            ));
            assert!(matches!(
                encode(&mut start(), StrView::Latin1(&buf), false, |_| Ok(())),
                Err(BindingError::Terminate(e)) if e == error
            ));
        }
        Ok(())
    }
}
