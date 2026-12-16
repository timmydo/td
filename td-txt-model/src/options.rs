//! GNU grep option names and numeric arguments.
/// Why gnulib's `argmatch` declined, which is not the same message.
pub enum NoMatch {
    Invalid,
    /// The value prefixed more than one name and matched none exactly.
    Ambiguous,
}

/// Prefer an exact name over any earlier prefixes, then a unique prefix.
/// An empty prefix matches every name. For grep's three directory modes,
/// this makes `-d ''` ambiguous.
pub fn argmatch<T: Copy>(value: &[u8], names: &[(&[u8], T)]) -> Result<T, NoMatch> {
    let mut hit = None;
    let mut ambiguous = false;
    for (name, payload) in names {
        if *name == value {
            return Ok(*payload);
        }
        if name.starts_with(value) {
            ambiguous |= hit.is_some();
            hit = Some(*payload);
        }
    }
    match hit {
        Some(payload) if !ambiguous => Ok(payload),
        Some(_) => Err(NoMatch::Ambiguous),
        None => Err(NoMatch::Invalid),
    }
}

/// A numeric option argument as GNU's reader takes one: leading whitespace, an
/// optional SIGN, decimal digits (leading zeros and all), and nothing after
/// them. What a negative MEANS is the caller's question -- `-m` reads one as no
/// limit where a context count refuses it -- so the sign is returned rather
/// than judged here.
struct Num {
    negative: bool,
    value: u64,
}

/// A value past what fits SATURATES rather than failing. GNU's reader does, and
/// any count past the input's length already means what the largest one means.
fn parse_num(v: &[u8]) -> Option<Num> {
    let mut i = 0usize;
    while matches!(v.get(i), Some(b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')) {
        i += 1;
    }
    let negative = match v.get(i) {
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
    let digits = v.get(i..)?;
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut value: u64 = 0;
    for b in digits {
        // The guard above makes every byte a digit, so the subtraction cannot
        // wrap; it saturates rather than `-` only because a bare `-` would
        // panic in debug if that guard were ever widened.
        value = value
            .saturating_mul(10)
            .saturating_add(u64::from(b.saturating_sub(b'0')));
    }
    Some(Num { negative, value })
}

/// `-m`'s argument. A NEGATIVE count is no limit at all -- but `-0` is a zero
/// like any other, since only the VALUE being negative makes it unbounded.
pub fn parse_max_count(v: &[u8]) -> Option<Option<u64>> {
    let n = parse_num(v)?;
    if n.negative && n.value != 0 {
        return Some(None);
    }
    Some(Some(n.value))
}

/// A context count. Negative is refused, `-0` again excepted.
pub fn parse_count(v: &[u8]) -> Option<usize> {
    let n = parse_num(v)?;
    if n.negative && n.value != 0 {
        return None;
    }
    // Saturating, not `try_from(..).ok()?`: a count past `usize` is still a
    // count, and td-txt counts rather than allocating for it.
    Some(usize::try_from(n.value).unwrap_or(usize::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_count_rejects_a_non_number() {
        assert_eq!(parse_count(b"12"), Some(12));
        assert_eq!(parse_count(b"1x"), None);
        assert_eq!(parse_count(b""), None);
    }

    /// The whole numeric grammar, byte by byte. Only LF is impossible in a
    /// corpus `## argv:` line -- it is ONE line -- but a raw VT/FF/CR there is
    /// an invisible byte in a file people read and edit, so all six live here.
    #[test]
    fn parse_num_takes_every_c_whitespace_byte_before_the_digits() {
        for ws in [b' ', b'\t', b'\n', 0x0b, 0x0c, b'\r'] {
            let arg = [ws, b'1'];
            assert_eq!(parse_count(&arg), Some(1), "leading {ws:#04x}");
            let signed = [ws, b'+', b'1'];
            assert_eq!(parse_count(&signed), Some(1), "leading {ws:#04x} then +");
            // Trailing is not leading: the same byte after the digits is fatal.
            let trailing = [b'1', ws];
            assert_eq!(parse_count(&trailing), None, "trailing {ws:#04x}");
        }
    }

    #[test]
    fn parse_num_saturates_rather_than_failing() {
        assert_eq!(parse_count(b"18446744073709551616"), Some(usize::MAX));
        assert_eq!(parse_count(b"99999999999999999999999999"), Some(usize::MAX));
        assert_eq!(
            parse_max_count(b"18446744073709551616"),
            Some(Some(u64::MAX))
        );
    }

    #[test]
    fn a_negative_means_what_the_option_says_it_means() {
        // A context count refuses one; `-m` reads it as no limit at all.
        assert_eq!(parse_count(b"-1"), None);
        assert_eq!(parse_max_count(b"-1"), Some(None));
        // `-0` is the negative whose VALUE is not, so both take it as a zero.
        assert_eq!(parse_count(b"-0"), Some(0));
        assert_eq!(parse_count(b"-00"), Some(0));
        assert_eq!(parse_max_count(b"-0"), Some(Some(0)));
    }

    #[test]
    fn parse_num_refuses_what_is_not_a_plain_decimal() {
        for bad in [
            &b"++1"[..],
            b"+-1",
            b"- 1",
            b"0x10",
            b"1e2",
            b"1_0",
            b"+",
            b"-",
            b".",
            b" ",
        ] {
            assert_eq!(parse_count(bad), None, "{bad:?}");
        }
        // Leading zeros are decimal, not octal.
        assert_eq!(parse_count(b"010"), Some(10));
    }

    /// The one property of `argmatch` that today's three names cannot exercise,
    /// since none of them prefixes another: an exact match found AFTER an
    /// ambiguity still wins. A scan that returned at the ambiguity would refuse
    /// `skip` here, which is what gnulib does not do.
    #[test]
    fn an_exact_argmatch_outranks_an_earlier_ambiguity() {
        let names: [(&[u8], u8); 3] = [(b"skip-all", 1), (b"skip-any", 2), (b"skip", 3)];
        assert_eq!(argmatch(b"skip", &names).ok(), Some(3));
        // Still ambiguous when nothing matches exactly, and order-independent.
        assert!(matches!(
            argmatch(b"skip-a", &names),
            Err(NoMatch::Ambiguous)
        ));
        assert!(matches!(argmatch(b"", &names), Err(NoMatch::Ambiguous)));
        assert_eq!(argmatch(b"skip-al", &names).ok(), Some(1));
        assert!(matches!(argmatch(b"nope", &names), Err(NoMatch::Invalid)));
    }
}
