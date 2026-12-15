//! Shell parameter slices. Errors carry the rejected length.
use td_std::prelude::*;

/// Resolve `offset`/`length` against a sequence of `total` elements, returning
/// the half-open range to take. A NEGATIVE offset counts back from the end; a
/// negative LENGTH is not a count but an end index measured from the end, so
/// `${v:1:-1}` drops the last character. A length that puts the end before the
/// start is fatal, as it is in bash -- the alternative is silently returning
/// nothing for what is almost always an arithmetic mistake.
fn bounds(
    total: usize,
    offset: i64,
    length: Option<i64>,
    end_relative: bool,
) -> Result<(usize, usize), i64> {
    let total_i = i64::try_from(total).unwrap_or(i64::MAX);
    let start = if offset < 0 {
        let s = total_i.saturating_add(offset);
        // Further back than the whole string reaches: bash yields NOTHING
        // rather than clamping to the front, and raises no error doing it --
        // not even with a length, which the in-range case below would refuse.
        if s < 0 {
            return Ok((0, 0));
        }
        s
    } else if offset > total_i {
        // Past the end is empty, and short-circuits BEFORE the length is
        // looked at: `${v:7:-9}` on six characters is empty where `${v:6:-9}`
        // is the error below. Clamping instead of returning would turn the
        // first into the second.
        return Ok((0, 0));
    } else {
        offset
    };
    let end = match length {
        None => total_i,
        // For a STRING a negative length is an end index measured from the
        // end. For the POSITIONALS bash has no such form and refuses it
        // outright -- but only once the offset is in range, since both
        // out-of-range offsets above answer empty without looking at all.
        Some(l) if l < 0 && end_relative => total_i.saturating_add(l),
        Some(l) if l < 0 => return Err(l),
        Some(l) => start.saturating_add(l).min(total_i),
    };
    if end < start {
        let n = length.unwrap_or(0);
        return Err(n);
    }
    let clamp = |v: i64| usize::try_from(v.clamp(0, total_i)).unwrap_or(0);
    Ok((clamp(start), clamp(end)))
}

pub fn scalar(value: &str, offset: i64, length: Option<i64>) -> Result<&str, i64> {
    let (a, b) = bounds(value.chars().count(), offset, length, true)?;
    let mut cuts = value.char_indices().map(|(i, _)| i);
    let start = cuts.nth(a).unwrap_or(value.len());
    if a == b {
        return Ok("");
    }
    let end = cuts.nth(b - a - 1).unwrap_or(value.len());
    Ok(value.get(start..end).unwrap_or_default())
}

/// Positional parameter zero participates in both forward and reverse offsets.
pub fn positionals<'a>(
    zero: &'a str,
    params: &'a [String],
    offset: i64,
    length: Option<i64>,
) -> Result<impl Iterator<Item = &'a str> + Clone, i64> {
    let (a, b) = bounds(params.len().saturating_add(1), offset, length, false)?;
    Ok(core::iter::once(zero)
        .chain(params.iter().map(String::as_str))
        .skip(a)
        .take(b - a))
}

/// A slice of a list operand, by INDEX as bash takes it: from the first
/// element whose index is at least `off` -- a negative `off` counting back
/// from one past the highest -- taking at most `len` of them.
pub fn elements(list: &mut Vec<(usize, String)>, off: i64, len: Option<i64>) -> Result<(), i64> {
    let end = list.last().map_or(0, |(i, _)| {
        i64::try_from(*i).unwrap_or(i64::MAX).saturating_add(1)
    });
    let from = if off < 0 {
        end.saturating_add(off)
    } else {
        off
    };
    if from < 0 {
        list.clear();
        return Ok(());
    }
    list.retain(|(i, _)| i64::try_from(*i).unwrap_or(i64::MAX) >= from);
    match len {
        None => {}
        Some(l) if l < 0 => return Err(l),
        Some(l) => list.truncate(usize::try_from(l).unwrap_or(usize::MAX)),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offsets_count_scalars_and_ignore_length_out_of_range() {
        assert_eq!(scalar("é日☀z", -3, Some(-1)), Ok("日☀"));
        assert_eq!(scalar("é日☀z", 1, Some(i64::MAX)), Ok("日☀z"));
        assert_eq!(scalar("é日☀z", 4, Some(-1)), Err(-1));
        assert_eq!(scalar("é日☀z", 5, Some(-1)), Ok(""));
        assert_eq!(scalar("z", i64::MIN, Some(i64::MIN)), Ok(""));
    }
    #[test]
    fn positional_offsets_include_zero_but_sparse_offsets_count_indices() {
        let args = [String::from("a"), String::from("b")];
        assert!(positionals("sh", &args, -3, Some(2))
            .unwrap()
            .eq(["sh", "a"]));
        assert!(positionals("sh", &args, -3, Some(-1)).is_err());
        assert!(positionals("sh", &args, -4, Some(-1))
            .unwrap()
            .next()
            .is_none());
        let mut sparse = vec![(2, String::from("a")), (9, String::from("b"))];
        elements(&mut sparse, -7, Some(1)).unwrap();
        assert_eq!(sparse, [(9, String::from("b"))]);
    }
}
