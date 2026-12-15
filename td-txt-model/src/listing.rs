//! Width parsing and byte escapes for sed listings.
/// `l`'s WIDTH ARGUMENT, from the number the script wrote. GNU keeps it in the
/// same `int` as `q`'s exit code, so it TRUNCATES to 32 bits — `l4294967306`
/// folds at 10 — and a result that is not POSITIVE never wraps.
pub fn list_width(w: Option<u64>) -> Option<usize> {
    match w.map(|v| u32::try_from(v & 0xffff_ffff).unwrap_or(0)) {
        // -1 is the SAME sentinel `q` has, and it means "no width argument", not
        // "never wrap": `l4294967295` folds where a bare `l` folds, which is at
        // `-l`'s width and only therefore at 70. Reading it as non-positive got
        // that wrong; reading it as 70 got the other half wrong.
        None | Some(u32::MAX) => None,
        Some(low32) => Some(match i32::try_from(low32) {
            Ok(n) => usize::try_from(n).unwrap_or(0),
            // Any OTHER negative really is "never wrap". No case can red this
            // arm -- the alternative is a width of ~4.3e9, which no line reaches.
            Err(_) => 0,
        }),
    }
}

/// C `atoi`: leading whitespace, an optional sign, decimal digits, and whatever
/// follows them ignored rather than diagnosed. It cannot fail, so a word with no
/// digits at all is 0. Both inputs to the fallback width are read with this —
/// `-l`'s argument and `COLS` — and neither is the reader the SCRIPT's own
/// numbers use, in two ways. Overflow SATURATES, because `strtol` clamps at
/// `LONG_MAX` where `in_integer` wraps: same digits, so `-l 18446744073709551626`
/// never folds while `l18446744073709551626` folds at 10. And the result is a C
/// `int`, so it can be NEGATIVE — `-l -4294967286` is a positive 10.
fn atoi(arg: &[u8]) -> i32 {
    let mut i = 0usize;
    // `strtol`'s leading run is C `isspace`, which is wider than `skip_blank`'s
    // space-and-tab: `-l '\v12'` is a width of 12.
    while matches!(arg.get(i), Some(b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')) {
        i += 1;
    }
    let negative = match arg.get(i) {
        Some(b'-') => {
            i += 1;
            true
        }
        Some(b'+') => {
            i += 1;
            false
        }
        _ => false,
    };
    // The magnitude a `long` can hold: one more below zero than above it.
    let limit = if negative {
        1u64 << 63
    } else {
        (1u64 << 63) - 1
    };
    let mut mag = 0u64;
    while let Some(d) = arg.get(i).filter(|b| b.is_ascii_digit()) {
        mag = mag
            .saturating_mul(10)
            .saturating_add(u64::from(*d - b'0'))
            .min(limit);
        i += 1;
    }
    // The low 32 bits of the two's-complement value, REINTERPRETED rather than
    // converted: the sign is part of the answer here, not a failure.
    let low32 = if negative {
        0u64.wrapping_sub(mag) & 0xffff_ffff
    } else {
        mag & 0xffff_ffff
    };
    let bits = u32::try_from(low32).unwrap_or(0);
    i32::from_ne_bytes(bits.to_ne_bytes())
}

/// `-l N`'s width. GNU keeps the width in an UNSIGNED counter, so a negative
/// `int` becomes a number no line reaches and folds nowhere — which is what 0,
/// the width `-l abc` gives, already means here.
pub fn line_length_arg(arg: &[u8]) -> usize {
    usize::try_from(atoi(arg)).unwrap_or(0)
}

/// `COLS`, the OTHER input to the fallback width, and it is not `-l` with a
/// different name. GNU takes `COLS - 1` -- one column kept back so a tty does not
/// wrap the line itself -- and only when the value exceeds 1, so `COLS=2` folds
/// at 1 while `COLS=1`, `COLS=0` and `COLS=abc` leave the default alone. The
/// comparison happens AFTER the `int` lands in that unsigned counter, so a
/// negative passes it as a huge number: `COLS=-1` folds nowhere rather than
/// leaving 70. `None` is "say nothing about the width".
pub fn cols_line_wrap(cols: &[u8]) -> Option<usize> {
    match atoi(cols) {
        n if n >= 2 => Some(usize::try_from(n - 1).unwrap_or(0)),
        n if n < 0 => Some(0),
        _ => None,
    }
}

/// Stream a sed listing in pieces of the caller's buffer size.
/// Empty scratch sends each escape or wrap directly.
pub fn list<E>(
    bytes: &[u8],
    width: usize,
    separator: u8,
    scratch: &mut [u8],
    mut write: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<(), E> {
    let mut used = 0;
    let mut emit = |chunk: &[u8]| -> Result<(), E> {
        if scratch.is_empty() {
            return write(chunk);
        }
        for &byte in chunk {
            if let Some(slot) = scratch.get_mut(used) {
                *slot = byte;
            }
            used += 1;
            if used == scratch.len() {
                write(scratch)?;
                used = 0;
            }
        }
        Ok(())
    };
    let mut col = 0usize;
    let mut push = |chunk: &[u8]| -> Result<(), E> {
        // `l 0` never wraps; `l 1` wraps before EVERY chunk, which GNU shows as a
        // leading `\` on its own since the test already holds at column 0.
        if width > 0 && col.saturating_add(chunk.len()) >= width {
            // The WRAP ends with the record separator, like the `$` below: under `-z`
            // GNU breaks a long `l` line with a backslash and a NUL, not a newline.
            emit(&[b'\\', separator])?;
            col = 0;
        }
        emit(chunk)?;
        col = col.saturating_add(chunk.len());
        Ok(())
    };
    for b in bytes {
        match *b {
            b'\\' => push(b"\\\\"),
            0x07 => push(b"\\a"),
            0x08 => push(b"\\b"),
            0x0c => push(b"\\f"),
            b'\n' => push(b"\\n"),
            b'\r' => push(b"\\r"),
            b'\t' => push(b"\\t"),
            0x0b => push(b"\\v"),
            c if (0x20..0x7f).contains(&c) => push(&[c]),
            c => push(&[
                b'\\',
                b'0' + (c >> 6),
                b'0' + ((c >> 3) & 7),
                b'0' + (c & 7),
            ]),
        }?
    }
    emit(&[b'$', separator])?;
    if let Some(tail) = scratch.get(..used).filter(|s| !s.is_empty()) {
        write(tail)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn escape_for_l(bytes: &[u8], width: usize, sep: u8, out: &mut Vec<u8>) {
        list(bytes, width, sep, &mut [0; 3], |chunk| {
            out.extend_from_slice(chunk);
            Ok::<_, ()>(())
        })
        .unwrap();
    }
    #[test]
    fn streamed_octal_output_and_sink_failure() {
        for size in 0..12 {
            let mut out = Vec::new();
            let mut scratch = vec![0; size];
            list(b"a\xff", 0, 0, &mut scratch, |chunk| {
                out.extend_from_slice(chunk);
                Ok::<_, ()>(())
            })
            .unwrap();
            assert_eq!(out, b"a\\377$\0");
        }
        let mut calls = 0;
        let result = list(b"abcdef", 0, 0, &mut [0; 2], |chunk| {
            calls += 1;
            assert_eq!(chunk, b"ab");
            Err(42)
        });
        assert_eq!(result, Err(42));
        assert_eq!(calls, 1);
    }
    /// `l` wraps with a backslash and the RECORD separator, and its guard is `> 0`:
    /// width 1 wraps before every chunk (so the line opens with a bare backslash),
    /// width 0 never wraps. Both were wrong: the wrap was hardcoded to a newline and
    /// the guard was `> 1`, so `l 1` behaved like `l 0`.
    #[test]
    fn list_wraps_on_the_record_separator_at_every_width() {
        let mut out = Vec::new();
        escape_for_l(b"abcdef", 1, b'\n', &mut out);
        assert_eq!(out, b"\\\na\\\nb\\\nc\\\nd\\\ne\\\nf$\n");
        out.clear();
        escape_for_l(b"abcdef", 0, b'\n', &mut out);
        assert_eq!(out, b"abcdef$\n");
        out.clear();
        escape_for_l(b"abcdef", 3, b'\n', &mut out);
        assert_eq!(out, b"ab\\\ncd\\\nef$\n");
        // Under `-z` both the wrap and the terminator are NUL.
        out.clear();
        escape_for_l(b"abcd", 3, 0, &mut out);
        assert_eq!(out, b"ab\\\0cd$\0");
    }

    /// The `atoi` grammar is pinned here rather than in the corpus because three
    /// of the six bytes `strtol` skips (VT, FF, CR) can only reach a `## argv:`
    /// line as raw bytes, invisible in a file people edit.
    #[test]
    fn atoi_reads_what_c_reads() {
        for pre in [" ", "\t", "\n", "\x0b", "\x0c", "\r", " \t\n\x0b\x0c\r"] {
            assert_eq!(atoi(format!("{pre}12").as_bytes()), 12, "{pre:?}");
        }
        assert_eq!(atoi(b"+12"), 12);
        assert_eq!(atoi(b"-12"), -12);
        assert_eq!(atoi(b"012"), 12);
        // Base 10 only, and the rest of the word is ignored rather than diagnosed.
        assert_eq!(atoi(b"12x"), 12);
        assert_eq!(atoi(b"0x10"), 0);
        // Nothing to read is 0.
        assert_eq!(atoi(b""), 0);
        assert_eq!(atoi(b"abc"), 0);
        assert_eq!(atoi(b"-"), 0);
        assert_eq!(atoi(b"+"), 0);
        // The whitespace run comes FIRST: a sign it follows is not a sign.
        assert_eq!(atoi(b"1 2"), 1);
        assert_eq!(atoi(b"- 12"), 0);
    }

    /// The two rules this reader does NOT share with the script's own numbers: it
    /// truncates to an `int`, and it saturates where they wrap.
    #[test]
    fn atoi_truncates_to_an_int_and_saturates_rather_than_wrapping() {
        assert_eq!(atoi(b"4294967306"), 10);
        assert_eq!(atoi(b"-4294967286"), 10);
        assert_eq!(atoi(b"4294967295"), -1);
        assert_eq!(atoi(b"2147483648"), i32::MIN);
        // Past a `long` the value clamps, so the low 32 bits stop tracking the
        // digits: wrapping would make this 10, as the command's width is.
        assert_eq!(atoi(b"18446744073709551626"), -1);
        assert_eq!(atoi(b"99999999999999999999999"), -1);
        assert_eq!(atoi(b"-99999999999999999999999"), 0);
    }

    /// `-l`'s width and `COLS` read the same number and then do DIFFERENT things
    /// with it: GNU keeps both in an unsigned counter, so every negative folds
    /// nowhere, but `COLS` also subtracts one and only acts above 1.
    #[test]
    fn the_two_fallback_inputs_differ_in_what_they_do_with_the_number() {
        assert_eq!(line_length_arg(b"10"), 10);
        assert_eq!(line_length_arg(b"4294967306"), 10);
        assert_eq!(line_length_arg(b"-4294967286"), 10);
        assert_eq!(line_length_arg(b"-5"), 0);
        assert_eq!(line_length_arg(b"abc"), 0);
        assert_eq!(line_length_arg(b"18446744073709551626"), 0);

        assert_eq!(cols_line_wrap(b"12"), Some(11));
        assert_eq!(cols_line_wrap(b"2"), Some(1));
        // Not greater than 1: the default stands, which is what `None` says.
        assert_eq!(cols_line_wrap(b"1"), None);
        assert_eq!(cols_line_wrap(b"0"), None);
        assert_eq!(cols_line_wrap(b"abc"), None);
        // The comparison is unsigned, so a negative is a huge count, not a small
        // one -- it folds nowhere rather than leaving the default alone.
        assert_eq!(cols_line_wrap(b"-1"), Some(0));
        assert_eq!(cols_line_wrap(b"-4294967286"), Some(9));
        assert_eq!(cols_line_wrap(b"4294967307"), Some(10));
    }

    /// -1 is the command width's "no width argument", and nothing else is.
    #[test]
    fn a_command_width_of_minus_one_defers_where_its_neighbours_do_not() {
        assert_eq!(list_width(None), None);
        assert_eq!(list_width(Some(4_294_967_295)), None);
        assert_eq!(list_width(Some(4_294_967_294)), Some(0));
        assert_eq!(list_width(Some(4_294_967_306)), Some(10));
        assert_eq!(list_width(Some(0)), Some(0));
        assert_eq!(list_width(Some(70)), Some(70));
    }
}
