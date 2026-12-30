//! Record filters. Comparison, field positions and character classes use the
//! C locale, including for records that are not UTF-8.
use crate::allocation::{self, Alloc};
use crate::text::{self, Error::Usage, Status, Work};
use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;

fn option<'a>(args: &mut &'a [OsString]) -> Option<&'a [u8]> {
    let (arg, rest) = args.split_first()?;
    if arg == "--" {
        *args = rest;
        return None;
    }
    let flags = arg
        .as_bytes()
        .strip_prefix(b"-")
        .filter(|s| !s.is_empty())?;
    *args = rest;
    Some(flags)
}

fn line_end(data: &[u8], sep: u8) -> &[u8] {
    data.strip_suffix(&[sep]).unwrap_or(data)
}

#[cfg(test)]
mod uniq_tests {
    use super::*;
    #[test]
    #[allow(clippy::unwrap_used)]
    fn uniq_reports_failed_record_reservation() {
        let dir = td_fs::TempDir::new("td-util-uniq-reservation").unwrap();
        let input = dir.join("input");
        std::fs::write(&input, b"first\nfirst\n").unwrap();
        let args = [input.into_os_string(), dir.join("out").into_os_string()];
        assert_eq!(uniq(&Alloc::new(0), &args), Ok(1));
        assert_eq!(uniq(&Alloc::new(1), &args), Ok(0));
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(uniq(&unlimited, &args), Ok(0));
        assert_eq!(std::fs::read(dir.join("out")).unwrap(), b"first\n");
    }
}

pub fn uniq(a: &Alloc, mut args: &[OsString]) -> Status {
    if let Some(info) = text::info(args, "uniq", "[-cdiuz] [INPUT [OUTPUT]]") {
        return info;
    }
    text::run("uniq", |out| {
        let (mut count, mut repeated, mut single, mut ignore_case) = (false, false, false, false);
        let mut sep = b'\n';
        while let Some(flags) = option(&mut args) {
            for flag in flags {
                match flag {
                    b'c' => count = true,
                    b'd' => repeated = true,
                    b'u' => single = true,
                    b'i' => ignore_case = true,
                    b'z' => sep = 0,
                    _ => return Err(Usage("usage: uniq [-cdiuz] [INPUT [OUTPUT]]")),
                }
            }
        }
        use std::os::fd::AsFd;
        use std::os::unix::fs::MetadataExt;

        let (input, output) = match args {
            [] => (None, None),
            [first] => (Some(first), None),
            [first, last] => (Some(first), Some(last)),
            _ => return Err(Usage("too many operands")),
        };
        let mut input = match input {
            Some(path) if path != "-" => match File::open(path) {
                Ok(file) => file,
                Err(e) => {
                    let _ = writeln!(std::io::stderr().lock(), "uniq: {}: {e}", path.display());
                    return Ok(1);
                }
            },
            _ => File::from(std::io::stdin().as_fd().try_clone_to_owned()?),
        };
        let mut file = if let Some(path) = output.filter(|p| *p != "-") {
            // Check the descriptors we actually use, including redirected stdin.
            let source = input.metadata()?;
            if source.is_dir() {
                return Err(Usage("input is a directory"));
            }
            let f = match File::options()
                .create(true)
                .write(true)
                .truncate(false)
                .open(path)
            {
                Ok(file) => file,
                Err(e) => {
                    let _ = writeln!(std::io::stderr().lock(), "uniq: {}: {e}", path.display());
                    return Ok(1);
                }
            };
            let target = f.metadata()?;
            if target.is_file() {
                if source.dev() == target.dev() && source.ino() == target.ino() {
                    return Err(Usage("input and output are the same file"));
                }
                f.set_len(0)?;
            }
            Some(f)
        } else {
            None
        };
        let out: &mut dyn Write = match &mut file {
            Some(f) => f,
            None => out,
        };
        let emit = |out: &mut dyn Write, line: &[u8], n: u64| -> Work {
            if n == 0 || (repeated && n == 1) || (single && n != 1) {
                return Ok(());
            }
            if count {
                write!(out, "{n:7} ")?;
            }
            out.write_all(line)?;
            out.write_all(&[sep])?;
            Ok(())
        };
        let mut previous: Vec<u8> = Vec::new();
        let mut n = 0;
        text::records(a, &mut input, sep, |record| {
            let line = line_end(record, sep);
            if n > 0
                && !(if ignore_case {
                    previous.eq_ignore_ascii_case(line)
                } else {
                    previous == line
                })
            {
                emit(out, &previous, n)?;
                n = 0;
            }
            if n == 0 {
                previous.clear();
                allocation::extend_from_slice_in(a, &mut previous, line)?;
            }
            n += 1;
            Ok(true)
        })?;
        emit(out, &previous, n)?;
        Ok(0)
    })
}

fn argument<'a>(value: &'a [u8], args: &mut &'a [OsString]) -> Work<&'a [u8]> {
    if !value.is_empty() {
        return Ok(value);
    }
    let (arg, rest) = args.split_first().ok_or(Usage("missing option argument"))?;
    *args = rest;
    Ok(arg.as_bytes())
}

fn positive(bytes: &[u8]) -> Work<usize> {
    if !bytes.iter().all(u8::is_ascii_digit) {
        return Err(Usage("expected a positive integer"));
    }
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .ok_or(Usage("expected a positive integer"))
}

fn delimiter(raw: &[u8]) -> Work<u8> {
    match raw {
        [] => Ok(0),
        [b] => Ok(*b),
        _ => Err(Usage("delimiter must be one byte")),
    }
}

#[derive(Default)]
struct Cut {
    fields: bool,
    suppress: bool,
    complement: bool,
    delim: Option<u8>,
    ranges: Vec<(usize, usize)>,
}
impl Cut {
    fn list(&mut self, a: &Alloc, list: &[u8]) -> Work {
        for part in list.split(|&b| b == b',') {
            let (start, end) = if let Some(i) = part.iter().position(|&b| b == b'-') {
                let (left, right) = part.split_at(i);
                let right = right.get(1..).unwrap_or_default();
                if left.is_empty() && right.is_empty() {
                    return Err(Usage("empty range"));
                }
                (
                    if left.is_empty() { 1 } else { positive(left)? },
                    if right.is_empty() {
                        usize::MAX
                    } else {
                        positive(right)?
                    },
                )
            } else {
                let n = positive(part)?;
                (n, n)
            };
            if start > end {
                return Err(Usage("descending range"));
            }
            allocation::push_in(a, &mut self.ranges, (start, end))?;
        }
        self.ranges.sort_unstable();
        Ok(())
    }

    fn selector(&self) -> impl FnMut(usize) -> bool + '_ {
        let mut ranges = self.ranges.iter().copied().peekable();
        move |index: usize| {
            while ranges.peek().is_some_and(|&(_, end)| end < index) {
                ranges.next();
            }
            self.complement != ranges.peek().is_some_and(|&(start, _)| start <= index)
        }
    }

    // When separators coincide, each record is a field of the same file.
    fn across_file(
        &self,
        a: &Alloc,
        input: &mut dyn std::io::Read,
        sep: u8,
        out: &mut dyn Write,
    ) -> Work {
        let mut chosen = self.selector();
        let mut index = 0usize;
        let mut wrote = false;
        text::records(a, input, sep, |field| {
            if index == 0 && !field.ends_with(&[sep]) {
                self.emit(field, sep, out)?;
                return Ok(true);
            }
            index = index.saturating_add(1);
            if chosen(index) {
                out.write_all(line_end(field, sep))?;
                out.write_all(&[sep])?;
                wrote = true;
            }
            Ok(true)
        })?;
        if index != 0 && !wrote && !self.suppress {
            out.write_all(&[sep])?;
        }
        Ok(())
    }

    fn emit(&self, line: &[u8], sep: u8, out: &mut dyn Write) -> Work {
        let mut chosen = self.selector();
        if self.fields {
            let delim = self.delim.unwrap_or(b'\t');
            if !line.contains(&delim) {
                if self.suppress {
                    return Ok(());
                }
                out.write_all(line)?;
            } else {
                let mut first = true;
                for (i, field) in line.split(|&b| b == delim).enumerate() {
                    if chosen(i + 1) {
                        if !first {
                            out.write_all(&[delim])?;
                        }
                        out.write_all(field)?;
                        first = false;
                    }
                }
            }
        } else {
            for (i, &b) in line.iter().enumerate() {
                if chosen(i + 1) {
                    out.write_all(&[b])?;
                }
            }
        }
        out.write_all(&[sep])?;
        Ok(())
    }
}

#[cfg(test)]
mod cut_tests {
    use super::*;

    #[test]
    fn refused_ranges_and_long_records_report_memory_failure() {
        let mut data = vec![b'x'; 32769];
        data.extend_from_slice(b"\nb\nc\nd\ne\nf\ng\nh\ni\nj\n");
        let run = |alloc: &Alloc| -> Work {
            let mut cut = Cut {
                fields: true,
                delim: Some(b'\n'),
                ..Cut::default()
            };
            cut.list(alloc, b"2,4,6,8,10")?;
            let mut out = Vec::new();
            cut.across_file(alloc, &mut data.as_slice(), b'\n', &mut out)?;
            assert_eq!(out, b"b\nd\nf\nh\nj\n");
            Ok(())
        };
        let first_success = (0..32).find(|&limit| match run(&Alloc::new(limit)) {
            Ok(()) => true,
            Err(error) => {
                assert!(matches!(error, text::Error::Memory), "{error:?}");
                false
            }
        });
        assert!(first_success.is_some_and(|n| n >= 2));
        assert!(run(&Alloc::UNLIMITED).is_ok());
    }
}

pub fn cut(a: &Alloc, mut args: &[OsString]) -> Status {
    if let Some(info) = text::info(
        args,
        "cut",
        "[-sz] [--complement] [-d BYTE] {-b|-c|-f} LIST [FILE...]",
    ) {
        return info;
    }
    text::run("cut", |out| {
        let mut c = Cut::default();
        let mut sep = b'\n';
        while let Some(flags) = option(&mut args) {
            if flags == b"-complement" {
                c.complement = true;
                continue;
            }
            let mut flags = flags;
            while let Some((&flag, rest)) = flags.split_first() {
                match flag {
                    b's' => c.suppress = true,
                    b'z' => sep = 0,
                    b'd' => {
                        c.delim = Some(delimiter(argument(rest, &mut args)?)?);
                        break;
                    }
                    b'b' | b'c' | b'f' => {
                        if !c.ranges.is_empty() {
                            return Err(Usage("only one list may be specified"));
                        }
                        c.fields = flag == b'f';
                        c.list(a, argument(rest, &mut args)?)?;
                        break;
                    }
                    _ => {
                        return Err(Usage(
                            "usage: cut [-sz] [--complement] [-d BYTE] {-b|-c|-f} LIST [FILE...]",
                        ))
                    }
                }
                flags = rest;
            }
        }
        if !c.fields && (c.suppress || c.delim.is_some()) {
            return Err(Usage("-d and -s require field mode (-f)"));
        }
        if c.ranges.is_empty() {
            return Err(Usage("expected a field or byte list"));
        }
        text::files("cut", args, |_, input| {
            if c.delim == Some(sep) {
                return c.across_file(a, input, sep, out);
            }
            text::records(a, input, sep, |line| {
                c.emit(line_end(line, sep), sep, out)?;
                Ok(true)
            })
        })
    })
}

fn class(name: &[u8]) -> Work<fn(&u8) -> bool> {
    Ok(match name {
        b"alnum" => u8::is_ascii_alphanumeric,
        b"alpha" => u8::is_ascii_alphabetic,
        b"digit" => u8::is_ascii_digit,
        b"blank" => |c| matches!(c, b' ' | b'\t'),
        b"cntrl" => u8::is_ascii_control,
        b"graph" => u8::is_ascii_graphic,
        b"lower" => u8::is_ascii_lowercase,
        b"upper" => u8::is_ascii_uppercase,
        b"xdigit" => u8::is_ascii_hexdigit,
        b"print" => |c| matches!(c, 32..=126),
        b"punct" => u8::is_ascii_punctuation,
        b"space" => |c| matches!(c, 9..=13 | b' '),
        _ => return Err(Usage("unknown character class")),
    })
}
fn symbol(bytes: &mut &[u8]) -> Work<u8> {
    let (&first, rest) = bytes.split_first().ok_or(Usage("empty set"))?;
    *bytes = rest;
    Ok(if first == b'\\' {
        text::escape(bytes).unwrap_or(b'\\')
    } else {
        first
    })
}

// Store the last position of each run so a numeric repeat never allocates
// or loops in proportion to the count in the argument.
struct ByteSet {
    runs: Vec<(u8, usize)>,
    len: usize,
    present: [bool; 256],
}

impl ByteSet {
    fn new() -> Self {
        Self {
            runs: Vec::new(),
            len: 0,
            present: [false; 256],
        }
    }

    fn add(&mut self, a: &Alloc, byte: u8, count: usize) -> Work {
        self.len = self.len.checked_add(count).ok_or(Usage("set too long"))?;
        allocation::push_in(a, &mut self.runs, (byte, self.len))?;
        if count != 0 {
            *self
                .present
                .get_mut(usize::from(byte))
                .ok_or(Usage("bad byte"))? = true;
        }
        Ok(())
    }

    fn complement(&self, a: &Alloc) -> Work<Self> {
        let mut inverse = Self::new();
        for byte in 0..=255u8 {
            if self.present.get(usize::from(byte)) == Some(&false) {
                inverse.add(a, byte, 1)?;
            }
        }
        Ok(inverse)
    }

    fn at(&self, position: usize) -> Option<u8> {
        let i = self.runs.partition_point(|&(_, end)| end < position);
        self.runs.get(i).map(|&(byte, _)| byte)
    }
}

// The parser only moves forward. After a miss, repeated literal openers
// cannot match that closing delimiter anywhere in the remaining bytes.
fn delimited<'a>(rest: &'a [u8], end: &[u8], possible: &mut bool) -> Option<(&'a [u8], &'a [u8])> {
    if !*possible {
        return None;
    }
    let Some(n) = rest.windows(end.len()).position(|s| s == end) else {
        *possible = false;
        return None;
    };
    Some((rest.get(..n)?, rest.get(n + end.len()..)?))
}

fn repetition<'a>(set: &'a [u8], possible: &mut bool) -> Work<Option<(u8, usize, &'a [u8])>> {
    let Some(mut rest) = set.strip_prefix(b"[").filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let byte = symbol(&mut rest)?;
    let Some(rest) = rest.strip_prefix(b"*") else {
        return Ok(None);
    };
    let Some((digits, after)) = delimited(rest, b"]", possible) else {
        return Ok(None);
    };
    let radix = if digits.starts_with(b"0") { 8 } else { 10 };
    let mut count = 0usize;
    for &digit in digits {
        let n = char::from(digit)
            .to_digit(radix)
            .ok_or(Usage("invalid repeat count"))?;
        count = count
            .checked_mul(radix as usize)
            .and_then(|x| x.checked_add(n as usize))
            .ok_or(Usage("repeat count too large"))?;
    }
    Ok(Some((byte, count, after)))
}

fn expand(a: &Alloc, mut set: &[u8], replacement_for: Option<usize>) -> Work<ByteSet> {
    let mut result = ByteSet::new();
    let mut fill = None;
    let (mut classes, mut equivalents, mut repeats) = (true, true, true);
    while !set.is_empty() {
        if let Some((name, after)) = set
            .strip_prefix(b"[:")
            .and_then(|s| delimited(s, b":]", &mut classes))
        {
            for b in (0..=255).filter(class(name)?) {
                result.add(a, b, 1)?;
            }
            set = after;
            continue;
        }
        if let Some((mut operand, after)) = set
            .strip_prefix(b"[=")
            .and_then(|s| delimited(s, b"=]", &mut equivalents))
        {
            let b = symbol(&mut operand)?;
            if !operand.is_empty() || replacement_for.is_some() {
                return Err(Usage("invalid equivalence class"));
            }
            result.add(a, b, 1)?;
            set = after;
            continue;
        }
        if let Some((byte, count, rest)) = repetition(set, &mut repeats)? {
            if count == 0 {
                let len = replacement_for.ok_or(Usage("fill requires a replacement set"))?;
                if fill.is_some() {
                    return Err(Usage("more than one fill"));
                }
                fill = Some((result.runs.len(), byte, len));
            }
            result.add(a, byte, count)?;
            set = rest;
            continue;
        }
        let first = symbol(&mut set)?;
        let last = if set.starts_with(b"-") && set.len() > 1 {
            set = set.get(1..).unwrap_or_default();
            symbol(&mut set)?
        } else {
            first
        };
        if first > last {
            return Err(Usage("descending byte range"));
        }
        for b in first..=last {
            result.add(a, b, 1)?;
        }
    }
    if let Some((i, byte, len)) = fill {
        let count = len.saturating_sub(result.len);
        if count > 0 {
            for (_, end) in result.runs.iter_mut().skip(i) {
                *end += count;
            }
            result.len = len;
            *result
                .present
                .get_mut(usize::from(byte))
                .ok_or(Usage("bad byte"))? = true;
        }
    }
    Ok(result)
}

#[test]
fn tr_reservation_refusals_leave_later_expansions_usable() -> Work {
    let set = b"[:digit:][x*]a-z";
    let mut attempts = 0;
    loop {
        match expand(&Alloc::new(attempts), set, Some(100)) {
            Err(text::Error::Memory) => attempts += 1,
            Ok(s) => {
                assert!(attempts > 0);
                assert_eq!(s.len, 100);
                assert_eq!(s.at(10), Some(b'9'));
                assert_eq!(s.at(74), Some(b'x'));
                assert_eq!(s.at(75), Some(b'a'));
                break;
            }
            Err(error) => return Err(error),
        }
        assert!(attempts <= 37);
    }
    let unlimited = Alloc::UNLIMITED;
    assert_eq!(expand(&unlimited, set, Some(100))?.len, 100);
    Ok(())
}

pub fn tr(a: &Alloc, mut args: &[OsString]) -> Status {
    if let Some(info) = text::info(args, "tr", "[-cdst] SET1 [SET2]") {
        return info;
    }
    text::run("tr", |out| {
        let (mut delete, mut squeeze, mut complement, mut truncate) = (false, false, false, false);
        while let Some(flags) = option(&mut args) {
            for flag in flags {
                match flag {
                    b'd' => delete = true,
                    b's' => squeeze = true,
                    b'c' | b'C' => complement = true,
                    b't' => truncate = true,
                    _ => return Err(Usage("usage: tr [-cdst] SET1 [SET2]")),
                }
            }
        }
        let (s, t) = match args {
            [s] if delete != squeeze => (s, None),
            [s, t] if !delete || squeeze => (s, Some(t)),
            _ => return Err(Usage("wrong number of sets")),
        };
        let mut src = expand(a, s.as_bytes(), None)?;
        if complement {
            src = src.complement(a)?;
        }
        let dst = if let Some(t) = t {
            let dst = expand(a, t.as_bytes(), (!delete).then_some(src.len))?;
            if !delete && !truncate && dst.len == 0 && src.len != 0 {
                return Err(Usage("empty replacement set"));
            }
            dst
        } else {
            ByteSet::new()
        };
        let mut map: [Option<u8>; 256] = std::array::from_fn(|i| Some(i as u8));
        for &(b, end) in &src.runs {
            let slot = map.get_mut(usize::from(b)).ok_or(Usage("bad byte"))?;
            if delete {
                *slot = None;
            } else if dst.len != 0 {
                *slot = dst.at(end.min(dst.len));
                if truncate && end >= dst.len {
                    break;
                }
            }
        }
        let squeezed = if t.is_some() {
            &dst.present
        } else {
            &src.present
        };
        let mut last = None;
        let mut bytes = [0; 8192];
        text::chunks(&mut io::stdin().lock(), |chunk| {
            let mut n = 0;
            for &b in chunk {
                if let Some(c) = map.get(usize::from(b)).copied().flatten() {
                    if squeeze && last == Some(c) && squeezed.get(usize::from(c)) == Some(&true) {
                        continue;
                    }
                    last = Some(c);
                    if n == bytes.len() {
                        out.write_all(&bytes)?;
                        n = 0;
                    }
                    *bytes.get_mut(n).ok_or(Usage("output overflow"))? = c;
                    n += 1;
                }
            }
            out.write_all(bytes.get(..n).unwrap_or_default())?;
            Ok(true)
        })?;
        Ok(0)
    })
}

#[derive(Default)]
struct Sort<'a> {
    reverse: bool,
    unique: bool,
    numeric: bool,
    key_numeric: bool,
    fold: bool,
    blank: bool,
    key: Option<(usize, usize)>,
    delim: Option<u8>,
    output: Option<&'a OsStr>,
}

fn numeric(bytes: &[u8]) -> (bool, &[u8], &[u8]) {
    let trimmed = skip_blanks(bytes);
    let negative = trimmed.starts_with(b"-");
    let v = trimmed.strip_prefix(b"-").unwrap_or(trimmed);
    let digits = |s: &[u8]| s.iter().take_while(|b| b.is_ascii_digit()).count();
    let (integer, tail) = v.split_at(digits(v));
    let integer = integer
        .get(integer.iter().take_while(|&&b| b == b'0').count()..)
        .unwrap_or_default();
    let tail = tail.strip_prefix(b".").unwrap_or_default();
    let fraction = tail.get(..digits(tail)).unwrap_or_default();
    let fraction = fraction
        .get(..fraction.len() - fraction.iter().rev().take_while(|&&b| b == b'0').count())
        .unwrap_or_default();
    (
        negative && (!integer.is_empty() || !fraction.is_empty()),
        integer,
        fraction,
    )
}

#[cfg(test)]
mod sort_tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn reservations_fail_before_output_is_opened() {
        let dir = td_fs::TempDir::new("td-util-sort-reservations").unwrap();
        let input = dir.join("input");
        let output = dir.join("output");
        std::fs::write(&input, b"b\na").unwrap();
        std::fs::write(&output, b"keep").unwrap();
        let args = [
            "-o".into(),
            output.as_os_str().into(),
            input.into_os_string(),
        ];
        let first_success = (0..16).find(|&limit| {
            let result = sort(&Alloc::new(limit), &args);
            if result == Ok(0) {
                return true;
            }
            assert_eq!(result, Ok(1));
            assert_eq!(std::fs::read(&output).unwrap(), b"keep");
            false
        });
        assert!(first_success.is_some_and(|n| n > 0));
        assert_eq!(std::fs::read(&output).unwrap(), b"a\nb\n");
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(sort(&unlimited, &args), Ok(0));
        assert_eq!(std::fs::read(&output).unwrap(), b"a\nb\n");
    }
}

fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

fn skip_blanks(line: &[u8]) -> &[u8] {
    let count = line.iter().take_while(|&&b| is_blank(b)).count();
    line.get(count..).unwrap_or_default()
}

impl Sort<'_> {
    fn key<'l>(&self, mut line: &'l [u8]) -> &'l [u8] {
        if let Some((first, last)) = self.key {
            let mut start = None;
            let mut pos = 0;
            for index in 1..=last {
                if index == first {
                    start = Some(pos);
                }
                let rest = line.get(pos..).unwrap_or_default();
                // An explicit separator falls between fields. Default blanks
                // belong to the field that follows them.
                pos += if let Some(delim) = self.delim {
                    rest.iter().position(|&b| b == delim).unwrap_or(rest.len())
                } else {
                    let word = skip_blanks(rest);
                    rest.len() - word.len() + word.iter().take_while(|&&b| !is_blank(b)).count()
                };
                if index == last || pos == line.len() {
                    break;
                }
                pos += usize::from(self.delim.is_some());
            }
            line = start.and_then(|s| line.get(s..pos)).unwrap_or_default();
        }
        if self.blank {
            skip_blanks(line)
        } else {
            line
        }
    }
    fn compare(&self, l: &[u8], r: &[u8]) -> Ordering {
        let (l, r) = (self.key(l), self.key(r));
        if self.numeric || self.key_numeric {
            let (neg, x, a) = numeric(l);
            let (other, y, b) = numeric(r);
            if neg != other {
                return other.cmp(&neg);
            }
            let cmp = x
                .len()
                .cmp(&y.len())
                .then_with(|| x.cmp(y))
                .then_with(|| a.cmp(b));
            if neg {
                cmp.reverse()
            } else {
                cmp
            }
        } else if self.fold {
            l.iter()
                .map(u8::to_ascii_uppercase)
                .cmp(r.iter().map(u8::to_ascii_uppercase))
        } else {
            l.cmp(r)
        }
    }
}

pub fn sort(a: &Alloc, mut args: &[OsString]) -> Status {
    if let Some(info) = text::info(
        args,
        "sort",
        "[-bfnruz] [-k FIELD[n][,END[n]]] [-t BYTE] [-o OUTPUT] [FILE...]",
    ) {
        return info;
    }
    text::run("sort", |out| {
        let mut options = Sort::default();
        let mut sep = b'\n';
        while let Some(mut flags) = option(&mut args) {
            while let Some((&f, rest)) = flags.split_first() {
                match f {
                    b'r' => options.reverse = true,
                    b'n' => options.numeric = true,
                    b'f' => options.fold = true,
                    b'b' => options.blank = true,
                    b'u' => options.unique = true,
                    b'z' => sep = 0,
                    b't' => {
                        let delimiter = match argument(rest, &mut args)? {
                            [b] => *b,
                            b"\\0" => 0,
                            _ => return Err(Usage("delimiter must be one byte")),
                        };
                        if options.delim.is_some_and(|d| d != delimiter) {
                            return Err(Usage("conflicting field separators"));
                        }
                        options.delim = Some(delimiter);
                        break;
                    }
                    b'o' => {
                        let output = OsStr::from_bytes(argument(rest, &mut args)?);
                        if options.output.is_some_and(|p| p != output) {
                            return Err(Usage("multiple output files specified"));
                        }
                        options.output = Some(output);
                        break;
                    }
                    b'k' => {
                        let key = argument(rest, &mut args)?;
                        let mut parts = key.split(|&b| b == b',');
                        let mut field = |v: &[u8]| {
                            if let Some(number) = v.strip_suffix(b"n") {
                                options.key_numeric = true;
                                positive(number)
                            } else {
                                positive(v)
                            }
                        };
                        let first = field(parts.next().unwrap_or_default())?;
                        let last = parts.next().map(field).transpose()?.unwrap_or(usize::MAX);
                        if parts.next().is_some() || options.key.is_some() || last < first {
                            return Err(Usage("unsupported sort key"));
                        }
                        options.key = Some((first, last));
                        break;
                    }
                    _ => return Err(Usage(
                        "usage: sort [-bfnruz] [-k FIELD[n][,END[n]]] [-t BYTE] [-o OUTPUT] [FILE...]",
                    )),
                }
                flags = rest;
            }
        }
        let mut lines = Vec::new();
        let status = text::files("sort", args, |_, input| {
            text::records(a, input, sep, |line| {
                let index = lines.len();
                let bytes = allocation::copy_vec(a, line_end(line, sep))?;
                allocation::push_in(a, &mut lines, (index, bytes))?;
                Ok(true)
            })
        })?;
        if status != 0 {
            return Ok(status);
        }
        lines.sort_unstable_by(|(i, l), (j, r)| {
            let order = options.compare(l, r);
            if !order.is_eq() {
                // A modified key ignores global ordering flags. Ties still
                // use the global direction unless -u keeps the first record.
                return if options.reverse && !options.key_numeric {
                    order.reverse()
                } else {
                    order
                };
            }
            if options.unique {
                i.cmp(j)
            } else if options.reverse {
                r.cmp(l)
            } else {
                l.cmp(r)
            }
        });
        let mut file = options.output.map(File::create).transpose()?;
        let target: &mut dyn Write = match &mut file {
            Some(f) => f,
            None => out,
        };
        let mut previous = None;
        for (_, line) in &lines {
            if options.unique && previous.is_some_and(|p| options.compare(p, line).is_eq()) {
                continue;
            }
            target.write_all(line)?;
            target.write_all(&[sep])?;
            previous = Some(line.as_slice());
        }
        Ok(0)
    })
}

struct Folding {
    width: usize,
    bytes: bool,
}

impl Folding {
    fn step(&self, col: usize, b: u8) -> usize {
        match b {
            8 if !self.bytes => col.saturating_sub(1),
            13 if !self.bytes => 0,
            9 if !self.bytes => col.saturating_add(8 - col % 8),
            _ => col.saturating_add(1),
        }
    }

    fn over(&self, col: usize, b: u8) -> bool {
        (self.bytes || b != 8) && self.step(col, b) > self.width
    }

    fn stream(&self, input: &mut dyn std::io::Read, out: &mut dyn Write) -> Work {
        let mut col = 0;
        let mut nonempty = false;
        text::chunks(input, |block| {
            let mut start = 0;
            for (i, &b) in block.iter().enumerate() {
                if b == b'\n' {
                    col = 0;
                    nonempty = false;
                    continue;
                }
                if nonempty && self.over(col, b) {
                    out.write_all(block.get(start..i).unwrap_or_default())?;
                    out.write_all(b"\n")?;
                    start = i;
                    col = 0;
                }
                nonempty = true;
                col = self.step(col, b);
            }
            out.write_all(block.get(start..).unwrap_or_default())?;
            Ok(true)
        })
    }

    fn words(
        &self,
        a: &Alloc,
        input: &mut dyn std::io::Read,
        out: &mut dyn Write,
        line: &mut Vec<u8>,
    ) -> Work {
        line.clear();
        let mut col = 0;
        text::chunks(input, |block| {
            for &b in block {
                if b == b'\n' {
                    out.write_all(line)?;
                    out.write_all(b"\n")?;
                    line.clear();
                    col = 0;
                    continue;
                }
                // The suffix after a blank may still fill the next line.
                while !line.is_empty() && self.over(col, b) {
                    let n = line
                        .iter()
                        .rposition(|c| matches!(c, b' ' | b'\t'))
                        .map_or(line.len(), |i| i + 1);
                    out.write_all(line.get(..n).unwrap_or_default())?;
                    out.write_all(b"\n")?;
                    line.drain(..n);
                    col = line.iter().fold(0, |c, &byte| self.step(c, byte));
                }
                allocation::push_in(a, line, b)?;
                col = self.step(col, b);
            }
            Ok(true)
        })?;
        out.write_all(line)?;
        Ok(())
    }
}

pub fn fold(a: &Alloc, mut args: &[OsString]) -> Status {
    if let Some(info) = text::info(args, "fold", "[-bs] [-w WIDTH] [FILE...]") {
        return info;
    }
    text::run("fold", |out| {
        let (mut width, mut bytes, mut words) = (80, false, false);
        while let Some(mut flags) = option(&mut args) {
            if flags.first().is_some_and(u8::is_ascii_digit) {
                width = positive(flags)?;
                continue;
            }
            while let Some((&f, rest)) = flags.split_first() {
                match f {
                    b'b' => bytes = true,
                    b's' => words = true,
                    b'w' => {
                        width = positive(argument(rest, &mut args)?)?;
                        break;
                    }
                    _ => return Err(Usage("usage: fold [-bs] [-w WIDTH] [FILE...]")),
                }
                flags = rest;
            }
        }
        let fold = Folding { width, bytes };
        let mut line = Vec::new();
        text::files("fold", args, |_, input| {
            if words {
                fold.words(a, input, out, &mut line)
            } else {
                fold.stream(input, out)
            }
        })
    })
}

#[cfg(test)]
mod fold_tests {
    use super::*;

    #[test]
    fn word_wrapping_recovers_from_each_failed_reservation() {
        let wrap = Folding {
            width: 19,
            bytes: false,
        };
        let run = |a: &Alloc| -> Work {
            let mut out = Vec::new();
            wrap.words(
                a,
                &mut b"hello verylongwordhere\n".as_slice(),
                &mut out,
                &mut Vec::new(),
            )?;
            assert_eq!(out, b"hello \nverylongwordhere\n");
            Ok(())
        };
        let success = (0..32).find(|&n| match run(&Alloc::new(n)) {
            Ok(()) => true,
            Err(err) => {
                assert!(matches!(err, text::Error::Memory), "{err:?}");
                false
            }
        });
        assert!(success.is_some_and(|n| n > 0));
        let unlimited = Alloc::UNLIMITED;
        assert!(run(&unlimited).is_ok());
    }

    #[test]
    fn plain_wrap_carries_column_between_chunks() {
        let wrap = Folding {
            width: 32768,
            bytes: false,
        };
        let data = [b'x'; 32769];
        let mut out = Vec::new();
        assert!(wrap.stream(&mut data.as_slice(), &mut out).is_ok());
        assert_eq!(out.len(), 32770);
        assert!(out.ends_with(b"x\nx"));
    }
}
