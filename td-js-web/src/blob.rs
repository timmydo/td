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
    if is(b"boundary") {
        let mut scratch = [0; BOUNDARY];
        let token = td_alloc::format_into(
            &mut scratch,
            format_args!(
                "td-form-data-{:016x}{:016x}",
                host.random_u64(),
                host.random_u64()
            ),
        )
        .map_err(|_| LIMIT)?;
        prepare(call, out, token.len())?;
        out.push_str_within_capacity(token)
            .map_err(Termination::from)?;
        return Ok(Reply::Text(out));
    }
    if is(b"separated") {
        let expected = call.number(3)? as usize;
        let bytes = call
            .buffer_source(2)?
            .ok_or(BindingError::Type("Expected bytes"))?;
        if bytes.len() > MAX_BLOB {
            return Err(LIMIT);
        }
        let len = bytes.len();
        let count = boundaries(host, bytes)?;
        call.charge(len as u32);
        return Ok(Reply::Bool(count == expected));
    }
    if is(b"encode") {
        let mode = call.number(3)? as u8;
        let bound = (call.number(4)? as usize).min(MAX_BLOB);
        let mut size = 0usize;
        part(host, call.text(2)?, mode, |s| {
            size += s.len();
            if size > bound {
                return Err(LIMIT);
            }
            Ok(())
        })?;
        let mut bytes = call.byte_storage(size)?;
        part(host, call.text(2)?, mode, |s| {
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
    let decode64 = is(b"atob");
    if decode64 || is(b"btoa") {
        let len = call.text(2)?.len();
        if len > MAX_BLOB {
            return Err(LIMIT);
        }
        call.charge((len * 2) as u32);
        let input = call.text(2)?;
        let mut size = 0;
        if decode64 {
            if !atob(host, input, |part| {
                size += part.len();
                Ok(())
            })? {
                return Ok(Reply::Null);
            }
        } else {
            if let StrView::Utf16(units) = input {
                for chunk in units.chunks(1024) {
                    check(host)?;
                    if chunk.iter().any(|&unit| unit > 255) {
                        return Ok(Reply::Null);
                    }
                }
            }
            size = len.div_ceil(3) * 4;
        }
        call.charge(size as u32);
        prepare(call, out, size)?;
        let input = call.text(2)?;
        let valid = if decode64 {
            atob(host, input, |part| Ok(out.push_str_within_capacity(part)?))?
        } else {
            btoa(host, input, out)?
        };
        return Ok(if valid { Reply::Text(out) } else { Reply::Null });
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

// HTML's forgiving decoder ignores ASCII whitespace and unused low bits.
fn atob(
    host: &mut dyn Host,
    text: StrView<'_>,
    mut write: impl FnMut(&str) -> Result<(), Termination>,
) -> Result<bool, Termination> {
    let mut bits = 0u8;
    let mut rest = 0u8;
    let mut padding = 0;
    let mut buf = [0; 4];
    for (i, unit) in text.units().enumerate() {
        if i % 1024 == 0 {
            check(host)?;
        }
        let Ok(b) = u8::try_from(unit) else {
            return Ok(false);
        };
        let value = match b {
            b' ' | b'\t' | b'\r' | b'\n' | 12 => continue,
            b'=' if padding < 2 => {
                padding += 1;
                continue;
            }
            _ if padding != 0 => return Ok(false),
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Ok(false),
        };
        let joined = (u16::from(rest) << 6) | u16::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            let byte = (joined >> bits) as u8;
            write(char::from(byte).encode_utf8(&mut buf))?;
        }
        rest = joined as u8;
    }
    Ok(bits != 6 && (padding == 0 || bits == 2 * padding))
}

fn btoa(
    host: &mut dyn Host,
    text: StrView<'_>,
    out: &mut BudgetString,
) -> Result<bool, Termination> {
    let mut part = [0; 768];
    let mut units = text.units();
    loop {
        let mut count = 0;
        for slot in &mut part {
            let Some(unit) = units.next() else { break };
            let Ok(byte) = u8::try_from(unit) else {
                return Ok(false);
            };
            *slot = byte;
            count += 1;
        }
        if count == 0 {
            return Ok(true);
        }
        let bytes = part.get(..count).ok_or(td_js::Fault::Corrupt)?;
        reader_write(host, bytes, true, out)?;
    }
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

// The first delimiter supplies the token. Count every occurrence, even
// one in file bytes. The caller retries with a fresh token on collision.
const BOUNDARY: usize = "td-form-data-".len() + 32;

fn boundaries(host: &mut dyn Host, bytes: &[u8]) -> Result<usize, BindingError> {
    let token = bytes.get(2..2 + BOUNDARY).ok_or(LIMIT)?;
    let mut count = 0;
    for (i, part) in bytes.windows(BOUNDARY).enumerate() {
        if i % 4096 == 0 {
            check(host)?;
        }
        if part == token {
            count += 1;
        }
    }
    Ok(count)
}

// Modes 2 to 4 encode a form value, control name and filename. Only
// filenames retain the difference between CR, LF and CR LF.
fn part(
    host: &mut dyn Host,
    input: StrView<'_>,
    mode: u8,
    mut append: impl FnMut(&str) -> Result<(), BindingError>,
) -> Result<(), BindingError> {
    encode(host, input, matches!(mode, 1..=3), |s| {
        append(match (mode, s) {
            (2, "\n") => "\r\n",
            (3, "\n") => "%0D%0A",
            (4, "\n") => "%0A",
            (4, "\r") => "%0D",
            (3 | 4, "\"") => "%22",
            _ => s,
        })
    })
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
            assert_eq!(
                atob(&mut start(), StrView::Latin1(&buf), |_| Ok(())),
                Err(error)
            );
            {
                let mut text = td_alloc::BudgetString::with_capacity(&budget, 8192)?;
                assert_eq!(
                    btoa(&mut start(), StrView::Latin1(&buf), &mut text),
                    Err(error)
                );
            }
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
