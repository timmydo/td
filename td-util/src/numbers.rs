use crate::allocation::{self, Alloc};
use crate::text::size;
use crate::text::{self, Error::Usage, Status, Work};
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
fn integer(s: &str) -> Work<i128> {
    s.parse().map_err(|_| Usage("expected an integer"))
}

fn sequence(mut args: &[OsString], out: &mut dyn Write) -> Work {
    let mut sep = &b"\n"[..];
    let mut pad = false;
    while let Some((arg, rest)) = args.split_first() {
        let raw = arg.as_bytes();
        if arg == "--" || !raw.starts_with(b"-") || matches!(raw.get(1), Some(b'0'..=b'9' | b'.')) {
            break;
        }
        args = rest;
        if arg == "--equal-width" {
            pad = true;
            continue;
        }
        if let Some(s) = raw.strip_prefix(b"--separator=") {
            sep = s;
            continue;
        }
        let mut flags = if arg == "--separator" {
            b"s".as_slice()
        } else {
            raw.strip_prefix(b"-")
                .filter(|s| !s.is_empty())
                .ok_or(Usage("missing option"))?
        };
        while let Some((&flag, tail)) = flags.split_first() {
            match flag {
                b'w' => pad = true,
                b's' => {
                    sep = if tail.is_empty() {
                        let (s, remaining) =
                            args.split_first().ok_or(Usage("missing separator"))?;
                        args = remaining;
                        s.as_bytes()
                    } else {
                        tail
                    };
                    break;
                }
                _ => return Err(Usage("unknown option")),
            }
            flags = tail;
        }
    }
    let (from, inc, to) = match text::no_options(args) {
        [last] => ("1", "1", text::plain(last)?),
        [first, last] => (text::plain(first)?, "1", text::plain(last)?),
        [first, step, last] => (text::plain(first)?, text::plain(step)?, text::plain(last)?),
        _ => return Err(Usage("usage: seq [-w] [-s SEP] [FIRST [STEP]] LAST")),
    };
    let precision = |s: &str| s.split_once('.').map_or(0, |(_, r)| r.len());
    let printed = precision(from).max(precision(inc));
    let decimals = printed.max(precision(to));
    let scale = 10i128
        .checked_pow(decimals as u32)
        .ok_or(Usage("too many digits"))?;
    let parse = |s: &str| -> Work<i128> {
        let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
        let whole = if matches!(whole, "-" | "+" | "") && !frac.is_empty() {
            0
        } else {
            integer(whole)?
        };
        let mut f = 0i128;
        for d in frac.bytes() {
            if !d.is_ascii_digit() {
                return Err(Usage("bad fraction"));
            }
            f = f * 10 + i128::from(d - b'0');
        }
        f *= 10i128.pow((decimals - frac.len()) as u32);
        whole
            .checked_mul(scale)
            .and_then(|n| n.checked_add(if s.starts_with('-') { -f } else { f }))
            .ok_or(Usage("number too large"))
    };
    let (mut n, step, last) = (parse(from)?, parse(inc)?, parse(to)?);
    if step == 0 {
        return Err(Usage("zero increment"));
    }
    let integer_width = |s: &str| {
        let whole = s.split_once('.').map_or(s, |(whole, _)| whole);
        whole.strip_prefix(['+', '-']).unwrap_or(whole).len().max(1)
            + usize::from(s.starts_with('-'))
    };
    let width = if pad {
        integer_width(from)
            .max(integer_width(inc))
            .max(integer_width(to))
    } else {
        0
    };
    let extra = 10u128.pow((decimals - printed) as u32);
    let mut first = true;
    while if step > 0 { n <= last } else { n >= last } {
        if !first {
            out.write_all(sep)?;
        }
        let negative = n < 0 || (first && n == 0 && from.starts_with('-'));
        first = false;
        if negative {
            out.write_all(b"-")?;
        }
        let columns = width.saturating_sub(usize::from(negative));
        let value = n.unsigned_abs();
        write!(out, "{:0columns$}", value / scale as u128)?;
        if printed != 0 {
            write!(out, ".{:0printed$}", (value % scale as u128) / extra)?;
        }
        let Some(next) = n.checked_add(step) else {
            break;
        };
        n = next;
    }
    if !first {
        out.write_all(b"\n")?;
    }
    Ok(())
}

pub fn seq(_: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = text::info(args, "seq", "[-w] [-s SEP] [FIRST [STEP]] LAST") {
        return info;
    }
    text::run("seq", |out| {
        sequence(args, out)?;
        Ok(0)
    })
}

#[derive(Clone, Copy)]
enum Quantity {
    Bytes(usize),
    Blocks(usize),
}

impl Default for Quantity {
    fn default() -> Self {
        Self::Blocks(usize::MAX)
    }
}

impl Quantity {
    fn parse(value: &str) -> Work<Self> {
        let n = size(value)?;
        // A trailing B also applies to scaled suffixes such as kB and MiB.
        Ok(if value.ends_with('B') {
            Self::Bytes(n)
        } else {
            Self::Blocks(n)
        })
    }

    fn offset(self, block: usize) -> Work<u64> {
        match self {
            Self::Bytes(n) => Some(n),
            Self::Blocks(n) => n.checked_mul(block),
        }
        .filter(|&n| n <= i64::MAX as usize)
        .map(|n| n as u64)
        .ok_or(Usage("offset overflow"))
    }

    fn limit(self, block: usize) -> usize {
        match self {
            Self::Bytes(n) => n.min(block),
            Self::Blocks(0) => 0,
            Self::Blocks(_) => block,
        }
    }
}

enum SyncMode {
    Data,
    All,
}

#[derive(Default)]
struct Copy<'a> {
    source: Option<&'a OsStr>,
    target: Option<&'a OsStr>,
    block: usize,
    count: Quantity,
    skip: u64,
    seek: u64,
    notrunc: bool,
    sync: Option<SyncMode>,
    full: bool,
    quiet: bool,
}

impl<'a> Copy<'a> {
    fn parse(args: &'a [OsString]) -> Work<Self> {
        let mut c = Self {
            block: 512,
            ..Self::default()
        };
        let (mut skip, mut seek) = (Quantity::Bytes(0), Quantity::Bytes(0));
        for arg in args {
            let bytes = arg.as_bytes();
            if let Some(name) = bytes.strip_prefix(b"if=") {
                c.source = Some(OsStr::from_bytes(name));
                continue;
            }
            if let Some(name) = bytes.strip_prefix(b"of=") {
                c.target = Some(OsStr::from_bytes(name));
                continue;
            }
            let (key, val) = text::plain(arg)?
                .split_once('=')
                .ok_or(Usage("expected NAME=VALUE"))?;
            match key {
                "bs" => c.block = size(val)?,
                "count" => c.count = Quantity::parse(val)?,
                "skip" => skip = Quantity::parse(val)?,
                "seek" => seek = Quantity::parse(val)?,
                "status" if val == "none" => c.quiet = true,
                "iflag" if val == "fullblock" => c.full = true,
                "conv" => {
                    for v in val.split(',') {
                        match v {
                            "notrunc" => c.notrunc = true,
                            "fsync" => c.sync = Some(SyncMode::All),
                            "fdatasync" => {
                                c.sync.get_or_insert(SyncMode::Data);
                            }
                            _ => return Err(Usage("unsupported conversion")),
                        }
                    }
                }
                _ => return Err(Usage("unsupported operand")),
            }
        }
        if c.block == 0 {
            return Err(Usage("block size is zero"));
        }
        c.skip = skip.offset(c.block)?;
        c.seek = seek.offset(c.block)?;
        Ok(c)
    }
    fn copy(
        &self,
        input: &mut dyn Read,
        out: &mut dyn Write,
        block: &mut [u8],
    ) -> Work<(u64, u64)> {
        let (mut full, mut partial) = (0, 0);
        let mut left = self.count;
        loop {
            let limit = left.limit(block.len());
            let buffer = block
                .get_mut(..limit)
                .ok_or(Usage("invalid block length"))?;
            let mut n = 0;
            while let Some(tail) = buffer.get_mut(n..).filter(|s| !s.is_empty()) {
                match input.read(tail) {
                    Ok(0) => break,
                    Ok(got) => {
                        n += got;
                        if !self.full {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            if n == 0 {
                break;
            }
            out.write_all(buffer.get(..n).ok_or(Usage("invalid block length"))?)?;
            if n == self.block {
                full += 1;
            } else {
                partial += 1;
            }
            left = match left {
                Quantity::Bytes(bytes) => Quantity::Bytes(bytes - n),
                Quantity::Blocks(blocks) => Quantity::Blocks(blocks - 1),
            };
        }
        out.flush()?;
        Ok((full, partial))
    }
}

fn advance(start: u64, count: u64) -> Work<u64> {
    start
        .checked_add(count)
        .filter(|&pos| pos <= i64::MAX as u64)
        .ok_or(Usage("offset overflow"))
}

fn skip_input(input: &mut (impl Read + Seek), count: u64) -> Work {
    if count == 0 {
        return Ok(());
    }
    match input.stream_position() {
        Ok(start) => {
            let end = advance(start, count)?;
            // Some streams accept a seek without advancing at all.
            match input.seek(SeekFrom::Start(end)) {
                Ok(pos) if pos == end => return Ok(()),
                Ok(pos) if pos == start => {}
                Ok(_) => return Err(Usage("incomplete input seek")),
                Err(e) if e.kind() == io::ErrorKind::NotSeekable => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotSeekable => {}
        Err(e) => return Err(e.into()),
    }
    let mut remaining = input.take(count);
    let mut scratch = [0; 8192];
    loop {
        match remaining.read(&mut scratch) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

pub fn dd(a: &Alloc, args: &[OsString]) -> Status {
    use std::os::fd::AsFd;
    const USAGE: &str = "[if=FILE] [of=FILE] [bs=N] [count=N] [skip=N] [seek=N] \
        [conv=FLAGS] [iflag=fullblock] [status=none]";
    if let Some(info) = text::info(args, "dd", USAGE) {
        return info;
    }
    text::run("dd", |_| {
        let options = Copy::parse(args)?;
        let length = options.count.limit(options.block);
        let mut block = allocation::filled_vec(a, length, 0u8)?;
        let mut input = match options.source {
            Some(path) => File::open(path)?,
            None => File::from(io::stdin().as_fd().try_clone_to_owned()?),
        };
        if input.metadata()?.is_dir() {
            return Err(Usage("input is a directory"));
        }
        skip_input(&mut input, options.skip)?;
        // Stdout's line buffer can hold a binary block while we wait for input.
        let mut target = match options.target {
            Some(path) => OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(!options.notrunc && options.seek == 0)
                .open(path)?,
            None => File::from(io::stdout().as_fd().try_clone_to_owned()?),
        };
        if options.seek != 0 {
            let end = advance(target.stream_position()?, options.seek)?;
            if target.seek(SeekFrom::Start(end))? != end {
                return Err(Usage("incomplete output seek"));
            }
            if options.target.is_some() && !options.notrunc && target.metadata()?.is_file() {
                target.set_len(end)?;
            }
        }
        let (full, partial) = match options.copy(&mut input, &mut target, &mut block) {
            Err(text::Error::Io(e))
                if options.target.is_some() && e.kind() == io::ErrorKind::BrokenPipe =>
            {
                return Err(Usage("output pipe closed"))
            }
            result => result?,
        };
        if let Some(mode) = options.sync {
            match mode {
                SyncMode::All => target.sync_all()?,
                SyncMode::Data => target.sync_data()?,
            }
        }
        if !options.quiet {
            let _ = writeln!(
                io::stderr().lock(),
                "{full}+{partial} records in\n{full}+{partial} records out"
            );
        }
        Ok(0)
    })
}

// Text is borrowed from argv. Computed numbers and any slices of them
// fit in the 40 bytes needed to print i128::MIN, sign included.
#[derive(Debug, Clone, Copy)]
enum Value<'a> {
    Text(&'a [u8]),
    Inline([u8; 40], u8),
}

impl<'a> Value<'a> {
    fn numeric(n: i128) -> Work<Self> {
        let mut buf = [0; 40];
        let len = allocation::format_into(&mut buf, format_args!("{n}"))
            .map_err(|_| Usage("integer too long"))?
            .len();
        Ok(Self::Inline(buf, len as u8))
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Self::Text(s) => s,
            Self::Inline(buf, len) => buf.get(..usize::from(*len)).unwrap_or_default(),
        }
    }

    fn slice(self, start: usize, end: usize) -> Work<Self> {
        let end = end.min(self.bytes().len());
        if start >= end {
            return Ok(Self::Text(b""));
        }
        if let Self::Text(s) = self {
            return Ok(Self::Text(s.get(start..end).ok_or(Usage("invalid slice"))?));
        }
        let bytes = self.bytes().get(start..end).ok_or(Usage("invalid slice"))?;
        let mut buf = [0; 40];
        buf.get_mut(..bytes.len())
            .ok_or(Usage("invalid slice"))?
            .copy_from_slice(bytes);
        Ok(Self::Inline(buf, bytes.len() as u8))
    }

    fn number(self) -> Work<i128> {
        let s = self.bytes();
        if s.starts_with(b"+") {
            return Err(Usage("expected an integer"));
        }
        std::str::from_utf8(s)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(Usage("expected an integer"))
    }

    fn position(self) -> usize {
        match self.number() {
            Ok(n) if n > 0 => usize::try_from(n).unwrap_or(usize::MAX),
            _ => 0,
        }
    }

    fn truth(self) -> bool {
        !self.bytes().is_empty() && !matches!(self.number(), Ok(0))
    }

    fn matches(self, pattern: Self) -> Work<Self> {
        use crate::regex::{Filter, OnBudget, Options, Regex};
        // The same recursion guard and reserved address space as td-txt.
        const STACK: usize = 256 << 20;
        const _: () = assert!(
            crate::regex::MAX_REPEAT_DEPTH as usize * crate::regex::REPEAT_FRAME_BUDGET <= STACK
        );
        std::thread::scope(|scope| {
            let worker =
                std::thread::Builder::new()
                    .stack_size(STACK)
                    .spawn_scoped(scope, move || {
                        let re = Regex::compile(
                            pattern.bytes(),
                            Options {
                                confusing_bracket_ok: true,
                                ..Options::default()
                            },
                        )
                        .map_err(|_| Usage("invalid regular expression"))?;
                        let anchored = Filter {
                            start: &|at| at == 0,
                            span: &|at, _| at == 0,
                        };
                        let result = re
                            .search_filtered(self.bytes(), 0, &anchored, OnBudget::Fail)
                            .map_err(|_| Usage("regular expression too complex"))?;
                        if re.group_count() == 0 {
                            return Self::numeric(result.map_or(0, |m| m.end()) as i128);
                        }
                        match result.and_then(|m| m.group(1)) {
                            Some((start, end)) => self.slice(start, end),
                            None => Ok(Self::Text(b"")),
                        }
                    })?;
            std::thread::ScopedJoinHandle::join(worker)
                .map_err(|_| Usage("regular expression failed"))?
        })
    }

    fn apply(self, op: &str, right: Self) -> Work<Self> {
        let n = match op {
            ":" => return self.matches(right),
            "|" => {
                return Ok(if self.truth() {
                    self
                } else if right.truth() {
                    right
                } else {
                    Self::Text(b"0")
                })
            }
            "&" => {
                return Ok(if self.truth() && right.truth() {
                    self
                } else {
                    Self::Text(b"0")
                })
            }
            "=" | "==" | "!=" | "<" | ">" | "<=" | ">=" => {
                let order = if let (Ok(l), Ok(r)) = (self.number(), right.number()) {
                    l.cmp(&r)
                } else {
                    self.bytes().cmp(right.bytes())
                };
                return Self::numeric(i128::from(match op {
                    "=" | "==" => order.is_eq(),
                    "!=" => !order.is_eq(),
                    "<" => order.is_lt(),
                    ">" => order.is_gt(),
                    "<=" => order.is_le(),
                    _ => order.is_ge(),
                }));
            }
            _ => {
                let (l, r) = (self.number()?, right.number()?);
                match op {
                    "+" => l.checked_add(r),
                    "-" => l.checked_sub(r),
                    "*" => l.checked_mul(r),
                    "/" => l.checked_div(r),
                    "%" => l.checked_rem(r),
                    _ => None,
                }
            }
        };
        Self::numeric(n.ok_or(Usage("arithmetic overflow or division by zero"))?)
    }
}

fn operand<'a>(args: &mut &'a [OsString]) -> Work<&'a [u8]> {
    let (arg, rest) = args.split_first().ok_or(Usage("missing operand"))?;
    *args = rest;
    Ok(arg.as_bytes())
}

fn expression<'a>(args: &mut &'a [OsString], min: u8, depth: u8, eval: bool) -> Work<Value<'a>> {
    if depth >= 64 {
        return Err(Usage("expression too deep"));
    }
    // Prefix operands bind more tightly than every binary operator.
    let primary = |args: &mut &'a [OsString]| expression(args, 7, depth + 1, eval);
    let mut value = match operand(args)? {
        b"(" => {
            let v = expression(args, 1, depth + 1, eval)?;
            if operand(args)? != b")" {
                return Err(Usage("missing closing parenthesis"));
            }
            v
        }
        b"+" => Value::Text(operand(args)?),
        b"match" => {
            let subject = primary(args)?;
            let pattern = primary(args)?;
            if eval {
                subject.matches(pattern)?
            } else {
                Value::Text(b"0")
            }
        }
        b"length" => Value::numeric(primary(args)?.bytes().len() as i128)?,
        b"index" => {
            let subject = primary(args)?;
            let set = primary(args)?;
            let mut present = [false; 256];
            for &b in set.bytes() {
                *present
                    .get_mut(usize::from(b))
                    .ok_or(Usage("invalid byte"))? = true;
            }
            let pos = subject
                .bytes()
                .iter()
                .position(|&b| present.get(usize::from(b)) == Some(&true));
            Value::numeric(pos.map_or(0, |i| i + 1) as i128)?
        }
        b"substr" => {
            let subject = primary(args)?;
            let start = primary(args)?.position();
            let length = primary(args)?.position();
            match start.checked_sub(1) {
                Some(from) => subject.slice(from, from.saturating_add(length))?,
                None => Value::Text(b""),
            }
        }
        b")" => return Err(Usage("unexpected parenthesis")),
        s => Value::Text(s),
    };
    while let Some(op) = args.first().and_then(|arg| arg.to_str()) {
        let priority = match op {
            "|" => 1,
            "&" => 2,
            "=" | "==" | "!=" | "<" | ">" | "<=" | ">=" => 3,
            "+" | "-" => 4,
            "*" | "/" | "%" => 5,
            ":" => 6,
            _ => break,
        };
        if priority < min {
            break;
        }
        operand(args)?;
        let needed = eval
            && match op {
                "|" => !value.truth(),
                "&" => value.truth(),
                _ => true,
            };
        let right = expression(args, priority + 1, depth + 1, needed)?;
        if eval {
            value = value.apply(op, right)?;
        }
    }
    Ok(value)
}

pub fn expr(_: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = text::info(args, "expr", "EXPRESSION") {
        return info;
    }
    text::run("expr", |out| {
        let mut args = text::no_options(args);
        let value = expression(&mut args, 1, 0, true)?;
        if !args.is_empty() {
            return Err(Usage("unexpected argument or unsupported operator"));
        }
        out.write_all(value.bytes())?;
        out.write_all(b"\n")?;
        Ok(u8::from(!value.truth()))
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn integer_precedence_overflow_and_short_circuit() {
        let parse = |s: &str| {
            let args = s
                .split_ascii_whitespace()
                .map(OsString::from)
                .collect::<Vec<_>>();
            expression(&mut args.as_slice(), 1, 0, true).and_then(Value::number)
        };
        assert_eq!(parse("( 5 + 2 ) * 3 - 1").unwrap(), 20);
        assert_eq!(parse("1 | 4 / 0").unwrap(), 1);
        assert!(parse("3 / 0").is_err());
        assert!(parse("170141183460469231731687303715884105727 + 1").is_err());
    }
    #[test]
    fn block_count_and_partial_final_read() {
        let args = ["bs=4".into(), "count=2".into()];
        let copy = Copy::parse(&args).unwrap();
        let mut out = Vec::new();
        assert_eq!(
            copy.copy(&mut &b"abcde"[..], &mut out, &mut [0; 4])
                .unwrap(),
            (1, 1)
        );
        assert_eq!(out, b"abcde");
        assert!(Copy::parse(&["bs=0".into()]).is_err());
    }

    struct Stream<'a> {
        bytes: &'a [u8],
        interrupt: bool,
    }
    impl Read for Stream<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if std::mem::take(&mut self.interrupt) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            (&mut self.bytes).take(1).read(buf)
        }
    }
    impl Seek for Stream<'_> {
        fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
            Ok(0)
        }
    }

    #[test]
    fn skipping_seeks_or_retries_an_interrupted_discard() {
        let mut file = io::Cursor::new(b"abc");
        file.set_position(1);
        skip_input(&mut file, 4).unwrap();
        assert_eq!(file.position(), 5);
        assert!(skip_input(&mut file, i64::MAX as u64).is_err());
        assert_eq!(file.position(), 5);
        let mut stream = Stream {
            bytes: b"abcd",
            interrupt: true,
        };
        skip_input(&mut stream, 2).unwrap();
        assert_eq!(stream.bytes, b"cd");
    }

    #[test]
    fn full_blocks_accumulate_short_reads_and_byte_counts_limit_reads() {
        for (flags, expected) in [
            ("count=1", b"a".as_slice()),
            ("iflag=fullblock", b"abc"),
            ("count=2B", b"ab"),
        ] {
            let args = ["bs=3".into(), "count=1".into(), flags.into()];
            let copy = Copy::parse(&args).unwrap();
            let mut out = Vec::new();
            let mut input = Stream {
                bytes: b"abcd",
                interrupt: false,
            };
            copy.copy(&mut input, &mut out, &mut [0; 3]).unwrap();
            assert_eq!(out, expected);
        }
    }

    #[test]
    fn reservations_precede_truncation_and_zero_count_needs_none() {
        let dir = td_fs::TempDir::new("td-util-dd-reserve").unwrap();
        let input = dir.join("input");
        let output = dir.join("output");
        std::fs::write(&input, b"copy").unwrap();
        std::fs::write(&output, b"keep").unwrap();
        let mut source = OsString::from("if=");
        source.push(&input);
        let mut target = OsString::from("of=");
        target.push(&output);
        let mut args = [source, target, "status=none".into(), "count=1".into()];
        assert_eq!(dd(&Alloc::new(0), &args), Ok(1));
        assert_eq!(std::fs::read(&output).unwrap(), b"keep");
        assert_eq!(dd(&Alloc::new(1), &args), Ok(0));
        assert_eq!(std::fs::read(&output).unwrap(), b"copy");
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(dd(&unlimited, &args), Ok(0));
        assert_eq!(std::fs::read(&output).unwrap(), b"copy");
        *args.last_mut().unwrap() = "count=0".into();
        assert_eq!(dd(&Alloc::new(0), &args), Ok(0));
        assert!(std::fs::read(&output).unwrap().is_empty());
    }

    #[test]
    fn fractional_steps_do_not_drift() {
        let mut out = Vec::new();
        sequence(&["-0.2".into(), "0.1".into(), "0.1".into()], &mut out).unwrap();
        assert_eq!(out, b"-0.2\n-0.1\n0.0\n0.1\n");
    }
}
