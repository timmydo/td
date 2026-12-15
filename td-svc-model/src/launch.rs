//! Decode bounded coordinator and leaf command lines without copying argv.
pub const VERB: &str = "pair-run";
/// The trampoline a `stop=leaf` leader runs through (DESIGN.md I7).
pub const LEAF_VERB: &str = "leaf-exec";
pub const MAX_ARGS: usize = 256;
pub const MAX_BYTES: usize = 32 * 1024;

pub fn validate_command(argv: &[impl AsRef<str>]) -> Result<(), &'static str> {
    if !argv
        .first()
        .is_some_and(|program| program.as_ref().starts_with('/'))
    {
        return Err("paired command needs an absolute executable path");
    }
    if !within_bounds(argv) {
        return Err("paired command exceeds argument bounds or contains NUL");
    }
    Ok(())
}

/// The bounds every command td-svc hands to itself through `/proc/self/exe`
/// keeps, a pair's two and a `stop=leaf` leader's.
pub fn within_bounds(argv: &[impl AsRef<str>]) -> bool {
    argv.len() <= MAX_ARGS
        && !argv.iter().any(|arg| arg.as_ref().contains('\0'))
        && argv
            .iter()
            .try_fold(0usize, |size, arg| size.checked_add(arg.as_ref().len()))
            .is_some_and(|size| size <= MAX_BYTES)
}

pub fn parse<T: AsRef<str>>(args: &[T]) -> Result<(&[T], &[T]), &'static str> {
    let count_text = args
        .first()
        .ok_or("pair-run needs an argument count")?
        .as_ref();
    let count = count_text
        .parse::<usize>()
        .map_err(|_| "invalid pair argument count")?;
    if !(1..=MAX_ARGS).contains(&count)
        || !matches!(count_text.as_bytes().first(), Some(b'1'..=b'9'))
    {
        return Err("invalid pair argument count");
    }
    let left = args
        .get(1..=count)
        .ok_or("truncated first paired command")?;
    let right = args
        .get(count + 1..)
        .filter(|args| !args.is_empty())
        .ok_or("missing second paired command")?;
    validate_command(left)?;
    validate_command(right)?;
    Ok((left, right))
}

/// `leaf-exec -- PROGRAM [ARG...]`, exactly, within a pair's bounds.
pub fn parse_leaf<T: AsRef<str>>(args: &[T]) -> Result<&[T], &'static str> {
    match args.split_first() {
        Some((separator, argv)) if separator.as_ref() == "--" && !argv.is_empty() => {
            if !within_bounds(argv) {
                return Err("leaf-exec command exceeds argument bounds or contains NUL");
            }
            Ok(argv)
        }
        _ => Err("leaf-exec needs -- PROGRAM [ARG...]"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn a_leaf_borrows_the_literal_tail() {
        let args = ["--", "command", "", "--"];
        let tail = parse_leaf(&args).unwrap();
        assert!(core::ptr::eq(tail, args.get(1..).unwrap()));
        assert!(parse_leaf(&["--"]).is_err());
        assert!(parse_leaf(&["--", "/a", "a\0b"]).is_err());
    }
    #[test]
    fn wire_arguments_preserve_empty_values_and_separator_lookalikes() {
        let input = ["4", "/first", "", "--", "1", "/second", "two words"];
        let (left, right) = parse(&input).unwrap();
        assert_eq!(left, ["/first", "", "--", "1"]);
        assert_eq!(right, ["/second", "two words"]);
    }

    #[test]
    fn malformed_pair_arguments_fail_before_spawn() {
        for input in [
            vec![],
            vec!["+1", "/a", "/b"],
            vec!["0", "/a", "/b"],
            vec!["01", "/a", "/b"],
            vec!["257", "/a", "/b"],
            vec!["1", "/a"],
            vec!["2", "/a"],
            vec!["1", "relative", "/b"],
            vec!["1", "/a", "relative"],
            vec!["1", "/a", "/b\0c"],
        ] {
            assert!(parse(&input).is_err(), "{input:?}");
        }
        assert!(validate_command(&vec!["/a"; MAX_ARGS + 1]).is_err());
        assert!(validate_command(&[format!("/{}", "a".repeat(MAX_BYTES))]).is_err());
    }
}
