/// Whole disks and partitions of the kinds td installs to and reads
/// from; never device-mapper, loop, RAM or optical nodes.
pub fn supported_name(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("vd").or_else(|| name.strip_prefix("sd")) {
        let letters = rest.bytes().take_while(u8::is_ascii_lowercase).count();
        return letters > 0
            && rest
                .get(letters..)
                .is_some_and(|tail| tail.bytes().all(|b| b.is_ascii_digit()));
    }
    let Some(rest) = name.strip_prefix("nvme") else {
        return false;
    };
    let Some((controller, rest)) = rest.split_once('n') else {
        return false;
    };
    let (namespace, partition) = rest
        .split_once('p')
        .map_or((rest, None), |(n, p)| (n, Some(p)));
    let number = |value: &str| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    number(controller) && number(namespace) && partition.is_none_or(number)
}

/// Parse a newline-free sysfs device number. Kernels use decimal digits
/// only. Keep malformed numbers distinct from overflow for boot diagnostics.
pub fn device_number(value: &str) -> Result<(u64, u64), &'static str> {
    const INVALID: &str = "invalid sysfs device number";
    let (major, minor) = value.split_once(':').ok_or(INVALID)?;
    let parse = |part: &str| -> Result<u64, &'static str> {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(INVALID);
        }
        part.parse().map_err(|_| "oversized sysfs device number")
    };
    Ok((parse(major)?, parse(minor)?))
}

#[cfg(test)]
mod tests {
    use super::device_number;

    #[test]
    fn device_numbers_are_unterminated_decimal_pairs() {
        assert_eq!(device_number("259:123"), Ok((259, 123)));
        for bad in ["1:2\n", "1:2:3", "+1:2", "1:-2", ":2", "1:"] {
            assert_eq!(device_number(bad), Err("invalid sysfs device number"));
        }
        assert_eq!(
            device_number("1:18446744073709551616"),
            Err("oversized sysfs device number")
        );
    }
}
