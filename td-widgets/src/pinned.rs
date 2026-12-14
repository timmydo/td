//! Pinned face loading policy. Callers resolve locations and read bytes.
use td_std::string::String;

/// Keep the bitmap choice entirely lazy, including directory discovery.
/// A storage refusal reports a static reason without allocating again.
pub fn load<T>(
    wanted: bool,
    read: impl FnOnce() -> Result<T, String>,
    report: impl FnOnce(&str),
) -> Option<T> {
    if !wanted {
        return None;
    }
    match read() {
        Ok(face) => Some(face),
        Err(why) => {
            report(if why.is_empty() {
                "font storage refused"
            } else {
                &why
            });
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_skips_discovery_and_failures_report_once() {
        let mut reads = 0;
        let mut notes = Vec::new();
        for (wanted, result, expected) in [
            (false, Err("disabled"), None),
            (true, Ok(7), Some(7)),
            (true, Err("missing"), None),
            (true, Err(""), None),
        ] {
            assert_eq!(
                load(
                    wanted,
                    || {
                        reads += 1;
                        result.map_err(String::from)
                    },
                    |why| notes.push(why.to_owned())
                ),
                expected
            );
        }
        assert_eq!(reads, 3);
        assert_eq!(notes, ["missing", "font storage refused"]);
    }
}
