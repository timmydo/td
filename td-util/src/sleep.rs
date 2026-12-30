//! Decimal intervals for sleep.

use crate::allocation::{self, Alloc};
use std::time::Duration;
fn invalid(a: &Alloc, msg: impl std::fmt::Display) -> String {
    allocation::format_in(a, format_args!("{msg}")).unwrap_or_else(|_| {
        crate::emit_err("td-util: out of memory\n");
        String::new()
    })
}

pub fn run(args: &[String]) -> Result<u8, String> {
    let usage =
        "usage: sleep NUMBER[SUFFIX]...\nSuffixes: s (seconds), m (minutes), h (hours), d (days)\n";
    let mut args = args;
    if let Some((first, rest)) = args.split_first() {
        match first.as_str() {
            "--help" => return crate::emit(usage).map(|()| 0),
            "--version" => return crate::emit("sleep (td-util)\n").map(|()| 0),
            "--" => args = rest,
            _ => {}
        }
    }
    let heap = crate::allocation::Alloc::UNLIMITED;
    if args.is_empty() {
        return Err(invalid(&heap, usage.trim_end()));
    }
    let mut total = Duration::ZERO;
    for spec in args {
        let next =
            parse(spec).map_err(|_| invalid(&heap, format_args!("invalid interval '{spec}'")))?;
        total = total.saturating_add(next);
    }
    std::thread::sleep(total);
    Ok(0)
}

/// Parse a nonnegative interval without an intermediate floating-point value.
pub(super) fn parse(spec: &str) -> Result<Duration, ()> {
    let spec = spec.strip_prefix('+').unwrap_or(spec);
    let (value, scale) = match spec.as_bytes().last() {
        Some(b's') => (spec.strip_suffix('s'), 1),
        Some(b'm') => (spec.strip_suffix('m'), 60),
        Some(b'h') => (spec.strip_suffix('h'), 3600),
        Some(b'd') => (spec.strip_suffix('d'), 86400),
        _ => (Some(spec), 1),
    };
    let value = value.ok_or(())?;
    if value.eq_ignore_ascii_case("inf") || value.eq_ignore_ascii_case("infinity") {
        return Ok(Duration::MAX);
    }
    let (mantissa, exponent) = match value.split_once(['e', 'E']) {
        Some((number, power)) => (number, power.parse::<i32>().map_err(|_| ())?),
        None => (value, 0),
    };
    let (whole, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = || whole.bytes().chain(frac.bytes());
    if mantissa == "." || mantissa.is_empty() || !digits().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    let point = whole.len().saturating_add_signed(exponent as isize);
    let count = whole.len() + frac.len();
    let mut units = digits()
        .take(point)
        .try_fold(0u64, |n, b| {
            n.checked_mul(10)?.checked_add(u64::from(b - b'0'))
        })
        .ok_or(())?;
    if units != 0 && point > count {
        units = units
            .checked_mul(10u64.checked_pow((point - count) as u32).ok_or(())?)
            .ok_or(())?;
    }
    let seconds = units.checked_mul(scale).ok_or(())?;
    // Work right to left so even a long fraction needs one carry. Round
    // up to keep a positive interval from becoming a disabled timeout.
    let unit_nanos = scale * 1_000_000_000;
    let mut nanos = 0;
    for b in digits().rev().take(count.saturating_sub(point)) {
        nanos = (u64::from(b - b'0') * unit_nanos + nanos).div_ceil(10);
    }
    if exponent < 0 {
        let zeros = (exponent.unsigned_abs() as usize).saturating_sub(whole.len());
        for _ in 0..zeros {
            if nanos <= 1 {
                break;
            }
            nanos = nanos.div_ceil(10);
        }
    }
    Duration::from_secs(seconds)
        .checked_add(Duration::from_nanos(nanos))
        .ok_or(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn scale_before_rounding_and_check_every_digit() {
        assert_eq!(
            parse(".50000000000000000000"),
            Ok(Duration::from_millis(500))
        );
        assert_eq!(parse("0.0000000005d"), Ok(Duration::from_nanos(43200)));
        assert_eq!(parse("0.0000000001"), Ok(Duration::from_nanos(1)));
        assert_eq!(
            parse("0.0000000000000000000000000000000001d"),
            Ok(Duration::from_nanos(1))
        );
        assert_eq!(parse("1e-3"), Ok(Duration::from_millis(1)));
        assert_eq!(parse("1.2E+1m"), Ok(Duration::from_secs(720)));
        assert_eq!(parse("5e-10d"), Ok(Duration::from_nanos(43200)));
        assert_eq!(parse("0e99999"), Ok(Duration::ZERO));
        for duration in ["inf", "+infinity", "+infd", "InFiNiTyh"] {
            assert_eq!(parse(duration), Ok(Duration::MAX));
        }
        for bad in [
            "1.00000000000001x",
            "1.00000000000001x0",
            "1e",
            "1e-2e3",
            "1e99",
            "1e--3",
            "e3",
            "1e1.2",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn decimal_seconds_exactly() {
        use std::time::Duration;
        assert_eq!(parse("1"), Ok(Duration::from_secs(1)));
        assert_eq!(parse("300"), Ok(Duration::from_secs(300)));
        assert_eq!(parse("0"), Ok(Duration::ZERO));
        assert_eq!(parse("0.5"), Ok(Duration::from_millis(500)));
        assert_eq!(parse(".2"), Ok(Duration::from_millis(200)));
        assert_eq!(parse("2."), Ok(Duration::from_secs(2)));
        assert_eq!(parse("0.000000001"), Ok(Duration::from_nanos(1)));
        assert_eq!(parse("1.25"), Ok(Duration::from_millis(1250)));
        assert_eq!(parse("1s"), Ok(Duration::from_secs(1)));
        assert_eq!(parse("+1m"), Ok(Duration::from_secs(60)));
        assert_eq!(parse(".25h"), Ok(Duration::from_secs(900)));
        assert_eq!(parse("2d"), Ok(Duration::from_secs(172800)));
        for bad in [
            "",
            ".",
            "-1",
            "abc",
            " 1",
            "1.2.3",
            "1e3.0",
            "10w",
            "18446744073709551615d",
        ] {
            assert!(parse(bad).is_err(), "'{bad}' was accepted as an interval");
        }
    }

    #[test]
    fn a_fractional_sleep_waits_its_fraction() {
        let start = std::time::Instant::now();
        assert_eq!(run(&["0.2".to_string()]), Ok(0));
        let waited = start.elapsed();
        assert!(
            waited >= std::time::Duration::from_millis(190),
            "sleep 0.2 returned after {waited:?}"
        );
    }

    /// The UNIT is seconds.
    ///
    /// `parse` returning 1 proves nothing about what `run` waits: `from_secs` ->
    /// `from_millis` left every other test green, and turns the /init device-settle
    /// loop (five iterations of `sleep 1`) into a 5 ms spin that expires the retry
    /// budget before /dev/vda appears — the same failure the rejection of `0.5`
    /// exists to prevent.
    #[test]
    fn a_one_second_sleep_really_waits_a_second() {
        let start = std::time::Instant::now();
        assert_eq!(run(&["1".to_string()]), Ok(0));
        let waited = start.elapsed();
        assert!(
            waited >= std::time::Duration::from_millis(900),
            "sleep 1 returned after {waited:?}; the unit is not seconds"
        );
    }

    #[test]
    fn multiple_operands_and_options() {
        let s = |l: &[&str]| l.iter().map(|a| (*a).to_string()).collect::<Vec<String>>();
        assert!(run(&s(&[])).is_err());
        assert_eq!(run(&s(&["--", "0d", "0m", "0.0s"])), Ok(0));
        assert!(run(&s(&["1", "bad"])).is_err());
        assert!(run(&s(&["-x"])).is_err());
        assert_eq!(run(&s(&["0"])), Ok(0));
    }
}
