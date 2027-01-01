//! forge_manifest — the per-check manifest a forge-mode `ready` hands the
//! forge's adapter (td-forge/WARM-CHECKS.md, "Verdicts in the guest";
//! CHECKS.md, "Forge mode").
//!
//! Every process of the run that answers a check, the hosted ready, its
//! `check` child, gate-run and the recipe-checks gate, appends one line per
//! answer to a run file in the checkout, which only the client `ready`
//! creates. The client assembles the lines under a header naming the
//! candidate's tree, its base, the trusted builder and its recorder digest,
//! and writes the result to the descriptor the adapter gave it. Code the
//! candidate runs can write that file too; the provenance rule covers it,
//! as it covers the exit status.

use std::io::{Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::ExitCode;

use crate::host_bin::LAST_OUTPUT;
use td_engine::allocation::{self, Alloc};

/// The run file, relative to the checkout.
pub(crate) const ENTRIES: &str = ".td-build-cache/forge-manifest-entries";
/// The one beside it, of what the failed steps wrote last. Apart, so that no
/// amount of it costs an answer.
const SAID: &str = ".td-build-cache/forge-manifest-said";
/// The most bytes of such a text: `\u{fffd}` for each byte.
const SAID_LIMIT: usize = 8 * LAST_OUTPUT;
pub(crate) const MAGIC: &str = "td-ready-manifest 1\n";
/// The most bytes of a manifest that the adapter takes, which it names here.
const LIMIT_ENV: &str = "TD_CHECK_FORGE_MANIFEST_BYTES";
/// What one takes that names none.
const UNNAMED: usize = 64 * 1024;
/// Room kept for the closing line.
const TRAILER: usize = 64;
/// What the client reads of a run file into memory. Code under check can
/// write the files too; some 60,000 answers fit.
const ENTRIES_LIMIT: usize = 8 << 20;
const FIELD_LIMIT: usize = 512;
const LINE_LIMIT: usize = 6 * FIELD_LIMIT;
const SLOWEST: usize = 20;
/// Linux `O_APPEND`, set as a flag: each entry lands
/// whole at the end however many processes append.
const O_APPEND: i32 = 0o2_000;

pub(crate) fn active() -> bool {
    crate::stage0::forge_mode()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// One Cargo preflight command.
    Cargo,
    /// One preflight step (`cargo-test` as a whole, `net-test`, ...).
    Preflight,
    /// One sandbox gate.
    Gate,
    /// One recipe check.
    RecipeCheck,
    /// A span of the run, timing only.
    Phase,
    /// A journal key other entries name.
    Key,
}

const KINDS: &[(Kind, &str)] = &[
    (Kind::Cargo, "cargo"),
    (Kind::Preflight, "preflight"),
    (Kind::Gate, "gate"),
    (Kind::RecipeCheck, "recipe-check"),
    (Kind::Phase, "phase"),
    (Kind::Key, "key"),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Answer {
    Pass,
    Fail,
    Reused,
    Deferred,
    Skipped,
    /// A phase or key, which answers nothing.
    None,
}

const ANSWERS: &[(Answer, &str)] = &[
    (Answer::Pass, "pass"),
    (Answer::Fail, "fail"),
    (Answer::Reused, "reused"),
    (Answer::Deferred, "deferred"),
    (Answer::Skipped, "skipped"),
    (Answer::None, "-"),
];

fn word<T: PartialEq + Copy>(table: &[(T, &'static str)], value: T) -> &'static str {
    table
        .iter()
        .find(|(v, _)| *v == value)
        .map_or("-", |(_, w)| w)
}

fn lookup<T: Copy>(table: &[(T, &'static str)], text: &str) -> Option<T> {
    table.iter().find(|(_, w)| *w == text).map(|(v, _)| *v)
}

/// One answer. `key` is a journal or memo key, a `Key` entry's name, or
/// `-`; `detail` is `-` or timing words such as `compile=1234`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Entry<'a> {
    pub kind: Kind,
    pub name: &'a str,
    pub answer: Answer,
    pub key: &'a str,
    pub millis: u64,
    pub detail: &'a str,
}

/// Printable ASCII and spaces only: no tab, line break or escape.
fn field_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= FIELD_LIMIT && s.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
}

/// `value` where the grammar takes it as a field, else `-`.
pub(crate) fn field_or_dash(value: Option<&str>) -> &str {
    value.filter(|v| field_ok(v)).unwrap_or("-")
}

/// The entry as one tab-separated line. Its origin is always `this`: the
/// run the header names. None for a field the grammar refuses.
pub(crate) fn line<'b>(entry: &Entry<'_>, buf: &'b mut [u8]) -> Option<&'b [u8]> {
    if !(field_ok(entry.name) && field_ok(entry.key) && field_ok(entry.detail)) {
        return None;
    }
    let text = allocation::format_into(
        buf,
        format_args!(
            "{}\t{}\t{}\t{}\t{}\t{}\tthis\n",
            word(KINDS, entry.kind),
            entry.name,
            word(ANSWERS, entry.answer),
            entry.key,
            entry.millis,
            entry.detail
        ),
    )
    .ok()?;
    Some(text.as_bytes())
}

/// One line read back, without its line break; None if it is not one
/// `line` writes.
pub(crate) fn parse_line(text: &str) -> Option<Entry<'_>> {
    let mut fields = text.split('\t');
    let mut next = || fields.next();
    let kind = lookup(KINDS, next()?)?;
    let name = next()?;
    let answer = lookup(ANSWERS, next()?)?;
    let key = next()?;
    let millis = next()?;
    let detail = next()?;
    if next()? != "this" || next().is_some() {
        return None;
    }
    if !millis.bytes().all(|b| b.is_ascii_digit()) || (millis.len() > 1 && millis.starts_with('0'))
    {
        return None;
    }
    let entry = Entry {
        kind,
        name,
        answer,
        key,
        millis: millis.parse().ok()?,
        detail,
    };
    let mut buf = [0; LINE_LIMIT];
    line(&entry, &mut buf)?;
    Some(entry)
}

/// Append an entry to the run file when forge mode is on. Best effort: a
/// missing entry costs a later reuse, never a pass.
pub(crate) fn record(root: &Path, entry: &Entry<'_>) {
    if active() {
        let _ = record_at(root, entry);
    }
}

/// Of what `said` keeps, the most for what follows the failed tests' output:
/// the list of their names and the program that ended so.
const CLOSING: usize = LAST_OUTPUT / 4;
/// The least room for one test's output before others are left out.
const TEST_OUTPUT: usize = 1024;
/// Room for a line that says what is left out.
const LEFT_OUT: usize = 64;

/// The line that libtest writes above what a failed test printed.
fn names_test(line: &[u8]) -> bool {
    line.strip_suffix(b"\r")
        .unwrap_or(line)
        .strip_prefix(b"---- ")
        .and_then(|line| line.strip_suffix(b" stdout ----"))
        .is_some_and(|name| !name.is_empty())
}

/// Where each line of `text` that `wanted` takes begins.
fn lines_at(text: &[u8], wanted: fn(&[u8]) -> bool) -> impl Iterator<Item = usize> + '_ {
    let mut next = 0;
    text.split(|b| *b == b'\n').filter_map(move |line| {
        let at = next;
        next += line.len() + 1;
        wanted(line).then_some(at)
    })
}

/// The part of a failed step's output that the manifest keeps, at most
/// `LAST_OUTPUT` bytes: its end, or, where there is more and tests failed,
/// what each of them printed and then the end. Other tests, programs they
/// started and other steps write between, so the end alone can lack it.
fn kept(admission: &Alloc, output: &[u8], out: &mut Vec<u8>) -> std::io::Result<()> {
    let end = |text: &'_ [u8], most: usize| text.len().saturating_sub(most);
    let mut add = |text: Option<&[u8]>| {
        allocation::extend_from_slice_in(admission, out, text.unwrap_or_default())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::OutOfMemory))
    };
    let tests = lines_at(output, names_test).count();
    let last = lines_at(output, names_test).last();
    let Some(last) = last.filter(|_| output.len() > LAST_OUTPUT) else {
        return add(output.get(end(output, LAST_OUTPUT)..));
    };
    // The list of names follows the last of them.
    let tail = output.get(last..).unwrap_or_default();
    let list = lines_at(tail, |line| line.trim_ascii_end() == b"failures:").last();
    let over = list.map_or(output.len(), |at| last + at);
    let closing = output.get(over..).unwrap_or_default();
    let closing = closing.get(end(closing, CLOSING)..).unwrap_or_default();
    let mut room = LAST_OUTPUT - LEFT_OUT - closing.len();
    let ends = lines_at(output, names_test).skip(1).chain([over]);
    for (nth, (from, to)) in lines_at(output, names_test).zip(ends).enumerate() {
        let text = output.get(from..to).unwrap_or_default();
        let share = (room / (tests - nth)).max(TEST_OUTPUT);
        let used = text.len().min(share);
        if used > room {
            let mut buf = [0; LEFT_OUT];
            let more = format_args!("[{} more failed tests' output left out]\n", tests - nth);
            add(allocation::format_into(&mut buf, more)
                .ok()
                .map(str::as_bytes))?;
            break;
        }
        room -= used;
        if used == text.len() {
            add(Some(text))?;
            continue;
        }
        let half = (used - LEFT_OUT) / 2;
        let mut buf = [0; LEFT_OUT];
        let cut = format_args!("\n[{} bytes left out]\n", text.len() - 2 * half);
        add(text.get(..half))?;
        add(allocation::format_into(&mut buf, cut)
            .ok()
            .map(str::as_bytes))?;
        add(text.get(end(text, half)..))?;
    }
    add(Some(closing))
}

/// Keep what `kept` takes of a failed step's output, for the entry of that kind and
/// name. Best effort, as `record`.
pub(crate) fn said(root: &Path, kind: Kind, name: &str, output: &[u8]) {
    if active() {
        let _ = said_line(&Alloc::UNLIMITED, kind, name, output)
            .and_then(|line| append(root, SAID, line.as_bytes()));
    }
}

/// A step of the check targets that runs before their gates, as an entry names
/// it. The one that tests the recipes counts as a recipe check, which the
/// forge runs a second time (td-forge/DESIGN.md, "A second run").
pub(crate) type Step = (Kind, &'static str);
pub(crate) const STAGE0: Step = (Kind::Gate, "stage0");
pub(crate) const EVALUATOR: Step = (Kind::Gate, "evaluator");
pub(crate) const COLD_PLACEMENT: Step = (Kind::Gate, "stage0-cold-placement");
pub(crate) const RECIPE_TESTS: Step = (Kind::RecipeCheck, "recipe-rs#0");
/// What failed where the targets did and recorded nothing that failed.
const TARGETS: Step = (Kind::Gate, "check-targets");

/// How one of these steps ended, and what a failed one wrote or why it failed.
pub(crate) fn step(
    root: &Path,
    (kind, name): Step,
    answer: Answer,
    millis: u64,
    why: Option<&[u8]>,
) {
    let entry = Entry {
        kind,
        name,
        answer,
        key: "-",
        millis,
        detail: "-",
    };
    record(root, &entry);
    if let Some(why) = why {
        said(root, kind, name, why);
    }
}

/// Record that the check targets exited `code` and no step says why, if so.
/// `beside` are failures that the preflights may have recorded meanwhile.
pub(crate) fn targets_ended(root: &Path, code: i32, beside: bool) {
    if code == 0 || !active() {
        return;
    }
    let mut entries = Vec::new();
    let _ = read_run_file(&Alloc::UNLIMITED, root, ENTRIES, &mut entries);
    if !names_a_failure(&entries, beside) {
        let why = allocation::format_in(
            &Alloc::UNLIMITED,
            format_args!(
                "The check targets exited {code} and recorded no step that failed. \
                 What they printed may say why.\n"
            ),
        );
        let why = why.unwrap_or_default();
        step(root, TARGETS, Answer::Fail, 0, Some(why.as_bytes()));
    }
}

fn names_a_failure(entries: &[u8], beside: bool) -> bool {
    entries
        .split(|b| *b == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok().and_then(parse_line))
        .filter(|e| e.answer == Answer::Fail)
        .any(|e| !beside || matches!(e.kind, Kind::Gate | Kind::RecipeCheck))
}

/// `said` for a step whose output is in a file.
pub(crate) fn said_in(root: &Path, kind: Kind, name: &str, output: &Path) {
    if !active() {
        return;
    }
    let mut end = [0; LAST_OUTPUT];
    if let Ok(end) = end_of(output, &mut end) {
        said(root, kind, name, end);
    }
}

fn end_of<'b>(output: &Path, buf: &'b mut [u8]) -> std::io::Result<&'b [u8]> {
    let mut file = std::fs::File::open(output)?;
    let from = file.metadata()?.len().saturating_sub(buf.len() as u64);
    file.seek(std::io::SeekFrom::Start(from))?;
    let mut used = 0;
    while let Some(rest) = buf.get_mut(used..).filter(|rest| !rest.is_empty()) {
        match file.read(rest) {
            Ok(0) => break,
            Ok(read) => used += read,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(buf.get(..used).unwrap_or_default())
}

/// `said KIND NAME TEXT` with tabs between, the text escaped as Rust writes a
/// string: one ASCII line whatever it is, U+FFFD for what is not UTF-8.
fn said_line(admission: &Alloc, kind: Kind, name: &str, output: &[u8]) -> std::io::Result<String> {
    if !field_ok(name) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let oom = |_| std::io::Error::from(std::io::ErrorKind::OutOfMemory);
    let mut text = Vec::new();
    kept(admission, output, &mut text)?;
    let kind = word(KINDS, kind);
    let mut line =
        allocation::format_in(admission, format_args!("said\t{kind}\t{name}\t")).map_err(oom)?;
    for part in text.utf8_chunks() {
        let text = part.valid().escape_default();
        let lost = match part.invalid() {
            [] => "",
            _ => "\\u{fffd}",
        };
        let text = format_args!("{text}{lost}");
        allocation::write_fmt_in(admission, &mut line, text).map_err(oom)?;
    }
    allocation::write_fmt_in(admission, &mut line, format_args!("\n")).map_err(oom)?;
    Ok(line)
}

/// Whether `said_line` can have written it. Code under check can write the
/// file too.
fn said_ok(raw: &[u8]) -> bool {
    let fields = |line: &str| {
        let mut fields = line.strip_prefix("said\t")?.split('\t');
        lookup(KINDS, fields.next()?)?;
        let name = field_ok(fields.next()?);
        let text = fields.next()?;
        let plain = text.bytes().all(|b| matches!(b, b' '..=b'~'));
        Some(name && plain && text.len() <= SAID_LIMIT && fields.next().is_none())
    };
    std::str::from_utf8(raw).ok().and_then(fields) == Some(true)
}

/// A phase's wall time since `started`.
pub(crate) fn phase(root: &Path, name: &str, started: std::time::Instant) {
    phase_detail(root, name, started.elapsed(), "-");
}

/// A phase that took `took`, with words on how it ran.
pub(crate) fn phase_detail(root: &Path, name: &str, took: std::time::Duration, detail: &str) {
    record(
        root,
        &Entry {
            kind: Kind::Phase,
            name,
            answer: Answer::None,
            key: "-",
            millis: u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
            detail,
        },
    );
}

/// The run file `name` of `root`, spelled into `buf` rather than allocated.
fn run_file<'a>(root: &Path, name: &str, buf: &'a mut [u8; 4096]) -> std::io::Result<&'a Path> {
    use std::os::unix::ffi::OsStrExt;
    let root = root.as_os_str().as_bytes();
    let parts: &[&[u8]] = &[root, b"/", name.as_bytes()];
    let mut used = 0;
    for part in parts {
        let end = used + part.len();
        buf.get_mut(used..end)
            .ok_or(std::io::ErrorKind::InvalidInput)?
            .copy_from_slice(part);
        used = end;
    }
    let path = buf.get(..used).ok_or(std::io::ErrorKind::InvalidInput)?;
    Ok(Path::new(std::ffi::OsStr::from_bytes(path)))
}

/// A run file must be a regular file: a FIFO planted there opens without
/// blocking (O_NONBLOCK) and is refused here.
fn regular(file: &std::fs::File) -> std::io::Result<()> {
    match file.metadata()?.is_file() {
        true => Ok(()),
        false => Err(std::io::ErrorKind::InvalidInput.into()),
    }
}

fn record_at(root: &Path, entry: &Entry<'_>) -> std::io::Result<()> {
    let mut buf = [0; LINE_LIMIT];
    // An answer that no line can carry still counts as omitted.
    append(root, ENTRIES, line(entry, &mut buf).unwrap_or(b"?\n"))
}

fn append(root: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    // Only the client creates the file, so a stray mode bit cannot grow it
    // across runs.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(crate::nar::O_NOFOLLOW | crate::sys::O_NONBLOCK as i32 | O_APPEND)
        .open(run_file(root, name, &mut [0; 4096])?)?;
    regular(&file)?;
    file.write_all(bytes)
}

/// Start the run files empty.
pub(crate) fn reset(root: &Path) -> std::io::Result<()> {
    start(root, ENTRIES)?;
    start(root, SAID)
}

fn start(root: &Path, name: &str) -> std::io::Result<()> {
    let mut buf = [0; 4096];
    let path = run_file(root, name, &mut buf)?;
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map(drop)
}

/// A run file's bytes, at most `ENTRIES_LIMIT` of them. If it has more, a
/// line that is no entry follows, so that something counts as omitted.
pub(crate) fn read_run_file(
    admission: &Alloc,
    root: &Path,
    name: &str,
    out: &mut Vec<u8>,
) -> std::io::Result<()> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(crate::nar::O_NOFOLLOW | crate::sys::O_NONBLOCK as i32)
        .open(run_file(root, name, &mut [0; 4096])?)?;
    regular(&file)?;
    let mut chunk = [0; 8192];
    let mut input = file.take(ENTRIES_LIMIT as u64);
    loop {
        let n = match input.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let bytes = chunk.get(..n).ok_or(std::io::ErrorKind::InvalidData)?;
        allocation::extend_from_slice_in(admission, out, bytes)
            .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
    }
    if input.into_inner().read(&mut [0; 1])? > 0 {
        allocation::extend_from_slice_in(admission, out, b"\nmore\n")
            .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
    }
    Ok(())
}

/// What binds a manifest to the run that wrote it.
pub(crate) struct Header<'a> {
    /// The candidate's tree, which every `this` origin names.
    pub tree: &'a str,
    /// The base the run measured against: the candidate's AGAINST.
    pub against: &'a str,
    /// SHA-256 of the trusted builder that ran `ready`. The checkout's own
    /// builder judges and records the gate and recipe-check entries.
    pub builder: &'a str,
    /// Its `PREFLIGHT_RECORDER_DIGEST`.
    pub recorder: &'a str,
}

/// How long a manifest may be for the adapter that said `named`.
fn limit(named: Option<&str>) -> std::io::Result<usize> {
    match named {
        None => Ok(UNNAMED),
        Some(text) => text
            .parse()
            .map_err(|_| std::io::Error::other("no such bound of a manifest")),
    }
}

/// The manifest: the header, every well-formed entry that fits in
/// `limit`, what failed steps said in the room these leave, and `end KEPT
/// OMITTED`, which counts entries alone.
pub(crate) fn assemble(
    admission: &Alloc,
    limit: usize,
    header: &Header<'_>,
    entries: &[u8],
    said: &[u8],
    out: &mut Vec<u8>,
) -> std::io::Result<()> {
    let oom = |_| std::io::Error::from(std::io::ErrorKind::OutOfMemory);
    for field in [header.tree, header.against, header.builder, header.recorder] {
        if field.is_empty() || field.len() > 64 || !field.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
    }
    let mut buf = [0; 512];
    let head = allocation::format_into(
        &mut buf,
        format_args!(
            "{MAGIC}tree {}\nagainst {}\nbuilder {}\nrecorder {}\n",
            header.tree, header.against, header.builder, header.recorder
        ),
    )
    .map_err(|_| std::io::ErrorKind::InvalidInput)?;
    allocation::extend_from_slice_in(admission, out, head.as_bytes()).map_err(oom)?;
    let (mut kept, mut omitted) = (0u64, 0u64);
    // What a manifest that fills must not lose comes first: the run's own
    // times, then what failed.
    for turn in 0..3 {
        for raw in entries.split(|b| *b == b'\n') {
            if raw.is_empty() {
                continue;
            }
            let entry = std::str::from_utf8(raw).ok().and_then(parse_line);
            let own = match entry {
                Some(e) if e.kind == Kind::Phase => 0,
                Some(e) if e.answer == Answer::Fail => 1,
                _ => 2,
            };
            if own != turn {
                continue;
            }
            if entry.is_none() || out.len() + raw.len() + 1 + TRAILER > limit {
                omitted += 1;
                continue;
            }
            allocation::extend_from_slice_in(admission, out, raw).map_err(oom)?;
            allocation::push_in(admission, out, b'\n').map_err(oom)?;
            kept += 1;
        }
    }
    for raw in said.split(|b| *b == b'\n') {
        if out.len() + raw.len() + 1 + TRAILER <= limit && said_ok(raw) {
            allocation::extend_from_slice_in(admission, out, raw).map_err(oom)?;
            allocation::push_in(admission, out, b'\n').map_err(oom)?;
        }
    }
    let tail = allocation::format_into(&mut buf, format_args!("end {kept} {omitted}\n"))
        .map_err(|_| std::io::ErrorKind::InvalidInput)?;
    allocation::extend_from_slice_in(admission, out, tail.as_bytes()).map_err(oom)
}

fn entries_of(manifest: &str) -> impl Iterator<Item = Entry<'_>> {
    manifest
        .strip_prefix(MAGIC)
        .unwrap_or_default()
        .lines()
        .skip(4)
        .filter_map(parse_line)
}

/// A detail word's value in milliseconds: `compile=1234` as written, or a
/// recipe check's `build=40.1`, in seconds with a decimal point.
fn detail_millis(detail: &str, name: &str) -> Option<u64> {
    let value = detail
        .split(' ')
        .find_map(|w| w.strip_prefix(name).and_then(|r| r.strip_prefix('=')))?;
    match value.contains('.') {
        true => seconds_millis(value),
        false => value.parse().ok(),
    }
}

/// `12.34` seconds as 12340.
fn seconds_millis(value: &str) -> Option<u64> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let mut millis = whole.parse::<u64>().ok()?.checked_mul(1000)?;
    let mut scale = 100;
    for digit in fraction.bytes() {
        if !digit.is_ascii_digit() {
            return None;
        }
        millis = millis.checked_add(u64::from(digit - b'0').saturating_mul(scale))?;
        scale /= 10;
    }
    Some(millis)
}

fn secs(millis: u64) -> impl std::fmt::Display {
    struct Secs(u64);
    impl std::fmt::Display for Secs {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}.{}s", self.0 / 1000, (self.0 % 1000) / 100)
        }
    }
    Secs(millis)
}

#[derive(Default)]
struct Tally {
    count: u64,
    millis: u64,
    part: u64,
    /// The time of the entries that report `part`: what it is a share of.
    timed: u64,
}

/// Where the run's time went, for the log the forge keeps: each phase, the
/// Cargo, gate and recipe-check totals with Cargo's compile share, and the
/// slowest checks. Summed times overlap where lanes ran in parallel.
pub(crate) fn summarize(manifest: &str, out: &mut impl Write) -> std::io::Result<()> {
    writeln!(
        out,
        "forge timings (td-forge/WARM-CHECKS.md, \"Verdicts in the guest\"):"
    )?;
    for e in entries_of(manifest).filter(|e| e.kind == Kind::Phase) {
        write!(out, "  phase {:<24} {:>9}", e.name, secs(e.millis))?;
        match e.detail {
            "-" => writeln!(out)?,
            detail => writeln!(out, " {detail}")?,
        }
    }
    let (mut cargo, mut gates, mut recipes, mut preflights) = (
        Tally::default(),
        Tally::default(),
        Tally::default(),
        Tally::default(),
    );
    let mut answers = [0u64; ANSWERS.len()];
    let mut slowest: [Option<Entry<'_>>; SLOWEST] = [None; SLOWEST];
    for e in entries_of(manifest) {
        let tally = match e.kind {
            Kind::Cargo => Some((&mut cargo, "compile")),
            Kind::Gate => Some((&mut gates, "-")),
            Kind::RecipeCheck => Some((&mut recipes, "build")),
            Kind::Preflight => Some((&mut preflights, "-")),
            Kind::Phase | Kind::Key => None,
        };
        let Some((tally, part)) = tally else {
            continue;
        };
        if let Some(slot) = ANSWERS
            .iter()
            .position(|(a, _)| *a == e.answer)
            .and_then(|i| answers.get_mut(i))
        {
            *slot = slot.saturating_add(1);
        }
        tally.count = tally.count.saturating_add(1);
        tally.millis = tally.millis.saturating_add(e.millis);
        if let Some(millis) = detail_millis(e.detail, part) {
            tally.part = tally.part.saturating_add(millis);
            tally.timed = tally.timed.saturating_add(e.millis);
        }
        if e.kind == Kind::Preflight {
            continue;
        }
        // Insertion into the fixed table of the slowest, longest first.
        let mut carry = Some(e);
        for slot in slowest.iter_mut() {
            match (carry, *slot) {
                (Some(c), Some(s)) if c.millis > s.millis => {
                    *slot = Some(c);
                    carry = Some(s);
                }
                (Some(c), None) => {
                    *slot = Some(c);
                    carry = None;
                }
                _ => {}
            }
        }
    }
    for (label, tally, part) in [
        ("preflight steps", &preflights, ""),
        ("cargo commands", &cargo, "compile"),
        ("gates", &gates, ""),
        ("recipe checks", &recipes, "build"),
    ] {
        if tally.count == 0 {
            continue;
        }
        write!(
            out,
            "  {label}: {} answered, {} summed",
            tally.count,
            secs(tally.millis)
        )?;
        if !part.is_empty() {
            let share = (u128::from(tally.part) * 100)
                .checked_div(u128::from(tally.timed))
                .unwrap_or(0);
            write!(
                out,
                ", {part} {} ({share}% of the {} reporting it)",
                secs(tally.part),
                secs(tally.timed)
            )?;
        }
        writeln!(out)?;
    }
    write!(out, "  answers:")?;
    for ((_, w), n) in ANSWERS.iter().zip(answers) {
        if n > 0 {
            write!(out, " {w} {n}")?;
        }
    }
    writeln!(out)?;
    writeln!(out, "  slowest:")?;
    for e in slowest.iter().flatten() {
        writeln!(
            out,
            "    {:>9} {} {} {}",
            secs(e.millis),
            word(KINDS, e.kind),
            e.name,
            e.detail
        )?;
    }
    Ok(())
}

/// Cargo's compile time from its `Finished ... in 1m 03s` line, for the
/// manifest's `compile=` detail: what part of a command was compilation.
pub(crate) fn cargo_compile_millis(output: &[u8]) -> Option<u64> {
    let mut total = None::<u64>;
    for raw in output.split(|b| *b == b'\n' || *b == b'\r') {
        let Some(millis) = std::str::from_utf8(raw).ok().and_then(finished_millis) else {
            continue;
        };
        total = Some(total.unwrap_or(0).saturating_add(millis));
    }
    total
}

/// One Cargo `Finished \`PROFILE\` ... in DURATION` line's duration.
fn finished_millis(line: &str) -> Option<u64> {
    let rest = line.trim_start().strip_prefix("Finished `")?;
    let (_, took) = rest.rsplit_once(" in ")?;
    let mut millis = 0u64;
    for part in took.trim().split(' ') {
        let value = |suffix: &str| part.strip_suffix(suffix);
        let add = if let Some(s) = value("ms") {
            s.parse::<u64>().ok()
        } else if let Some(s) = value("s") {
            seconds_millis(s)
        } else if let Some(m) = value("m") {
            m.parse::<u64>().ok().and_then(|m| m.checked_mul(60_000))
        } else if let Some(h) = value("h") {
            h.parse::<u64>().ok().and_then(|h| h.checked_mul(3_600_000))
        } else {
            None
        };
        millis = millis.checked_add(add?)?;
    }
    Some(millis)
}

/// `ready --forge` without `TD_CHECK_FORGE=1`: every process the run
/// starts reads the mode from the environment, so the flag alone would
/// leave them reusing. Some refusal to print, or None.
pub(crate) fn refuse_flag(forge: bool) -> Option<&'static str> {
    (forge && !active()).then_some("ready: --forge needs TD_CHECK_FORGE=1 in the environment")
}

/// The commit `base` names, as the run starts: the manifest's AGAINST.
pub(crate) fn against(root: &Path, base: &str) -> Option<Hex> {
    let mut spec = [0; 512];
    let spec = allocation::format_into(&mut spec, format_args!("{base}^{{commit}}")).ok()?;
    git_hex(root, &["rev-parse", "--verify", spec])
}

/// A full object id or digest in hex, held without allocating.
pub(crate) struct Hex {
    bytes: [u8; 64],
    len: usize,
}

impl Hex {
    fn text(&self) -> &str {
        self.bytes
            .get(..self.len)
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or_default()
    }

    fn of(text: &[u8]) -> Option<Self> {
        let mut hex = Self {
            bytes: [0; 64],
            len: text.len(),
        };
        hex.bytes.get_mut(..text.len())?.copy_from_slice(text);
        (matches!(text.len(), 40 | 64) && text.iter().all(u8::is_ascii_hexdigit)).then_some(hex)
    }
}

fn git_hex(root: &Path, args: &[&str]) -> Option<Hex> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .output()
        .ok()?;
    let line = out.stdout.strip_suffix(b"\n")?;
    out.status.success().then(|| Hex::of(line)).flatten()
}

/// A forge-mode run: the checks, then the manifest of how each was answered
/// to the adapter's pipe on standard input. A pass whose manifest cannot be
/// written is no verdict: exit 2, which the adapter reports as no result. A
/// failure needs no manifest and stands.
pub(crate) fn run(root: &Path, against: &Hex, checks: impl FnOnce() -> ExitCode) -> ExitCode {
    let sink = match sink() {
        Ok(sink) => sink,
        Err(e) => {
            eprintln!("ready: --forge: {e}");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = reset(root) {
        eprintln!("ready: --forge: cannot start the manifest's run file: {e}");
        return ExitCode::from(2);
    }
    // Without them this run is as good; only later ones reuse nothing of it.
    if let Err(e) = td_engine::forge_passes::start(root) {
        eprintln!("ready: --forge: this run keeps no answers: {e}");
    }
    let started = std::time::Instant::now();
    let watch = crate::check_memory::FreeWatch::start();
    let code = checks();
    let mut buf = [0; 64];
    let low = watch.and_then(|w| w.finish()).and_then(|low| {
        let (mib, at) = (low.bytes / (1024 * 1024), low.at.as_millis());
        allocation::format_into(&mut buf, format_args!("low-mib={mib} low-at={at}")).ok()
    });
    phase_detail(root, "ready", started.elapsed(), low.unwrap_or("-"));
    match write(root, against, sink) {
        Ok(()) => code,
        Err(e) => {
            eprintln!("ready: --forge: the manifest was not written: {e}");
            without_manifest(code)
        }
    }
}

fn without_manifest(code: ExitCode) -> ExitCode {
    if code == ExitCode::SUCCESS {
        return ExitCode::from(2);
    }
    code
}

/// The adapter's pipe: standard input, the one descriptor host-sandbox
/// passes on. Duplicated close-on-exec, so nothing the run spawns inherits
/// the copy written through; the check host, where every check runs,
/// starts with standard input on /dev/null.
fn sink() -> std::io::Result<std::fs::File> {
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileTypeExt;
    let file = std::fs::File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    if !file.metadata()?.file_type().is_fifo() {
        return Err(std::io::Error::other(
            "standard input is not a pipe to write the manifest to",
        ));
    }
    Ok(file)
}

fn write(root: &Path, against: &Hex, mut sink: std::fs::File) -> std::io::Result<()> {
    let tree = git_hex(root, &["rev-parse", "--verify", "HEAD^{tree}"])
        .ok_or_else(|| std::io::Error::other("git cannot name HEAD's tree"))?;
    let builder = self_digest()?;
    let named = std::env::var_os(LIMIT_ENV);
    let limit = limit(named.as_deref().map(|n| n.to_str().unwrap_or_default()))?;
    let (mut entries, mut said) = (Vec::new(), Vec::new());
    let admission = Alloc::UNLIMITED;
    read_run_file(&admission, root, ENTRIES, &mut entries)?;
    // Without it the manifest is as good.
    let _ = read_run_file(&admission, root, SAID, &mut said);
    let mut manifest = Vec::new();
    assemble(
        &admission,
        limit,
        &Header {
            tree: tree.text(),
            against: against.text(),
            builder: builder.text(),
            recorder: crate::affected::PREFLIGHT_RECORDER_DIGEST,
        },
        &entries,
        &said,
        &mut manifest,
    )?;
    let text = std::str::from_utf8(&manifest)
        .map_err(|_| std::io::Error::other("the manifest is not text"))?;
    let mut out = std::io::stdout().lock();
    writeln!(out)?;
    summarize(text, &mut out)?;
    let mut digest = crate::sha256::Sha256::new();
    digest.update(&manifest);
    writeln!(
        out,
        "forge manifest: {} bytes, sha256 {}",
        manifest.len(),
        Base16(&digest.finalize())
    )?;
    out.flush()?;
    sink.write_all(&manifest)
}

struct Base16<'a>(&'a [u8]);

impl std::fmt::Display for Base16<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

/// SHA-256 of this td-builder's executable, as the adapter hashes the
/// trusted builder it mounted.
fn self_digest() -> std::io::Result<Hex> {
    let mut file = std::fs::File::open("/proc/self/exe")?;
    let mut digest = crate::sha256::Sha256::new();
    let mut chunk = [0; 65536];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => digest.update(chunk.get(..n).unwrap_or_default()),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let mut hex = [0; 64];
    let text = allocation::format_into(&mut hex, format_args!("{}", Base16(&digest.finalize())))
        .map_err(|_| std::io::Error::other("digest"))?;
    Hex::of(text.as_bytes()).ok_or_else(|| std::io::Error::other("digest"))
}

/// Run test `test`'s `body` in two children of this test binary, one in
/// forge mode and one not, each with its own HOME and TD_CHECK_FULL unset:
/// the modes are read from the environment, which a test must not set in
/// its own process.
#[cfg(test)]
pub(crate) fn in_both_modes(test: &str, body: impl Fn(bool)) {
    const CHILD: &str = "TD_TEST_FORGE_MODE";
    if let Some(mode) = std::env::var_os(CHILD) {
        body(mode == "1");
        return;
    }
    for forge in [false, true] {
        let home = crate::test_temp::TempDir::new("forge-mode-home").unwrap();
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(CHILD, if forge { "1" } else { "0" })
            .env("HOME", &*home)
            .env_remove("TD_CHECK_FULL")
            .env_remove(td_engine::exit::CHECK_FORGE_ENV);
        if forge {
            cmd.env(td_engine::exit::CHECK_FORGE_ENV, "1");
        }
        let output = cmd.output().unwrap();
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && log.contains("1 passed"),
            "{test} (forge {forge}): {output:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_field<'a>(manifest: &'a str, name: &str) -> Option<&'a str> {
        let body = manifest.strip_prefix(MAGIC)?;
        body.lines()
            .take(4)
            .find_map(|l| l.strip_prefix(name).and_then(|rest| rest.strip_prefix(' ')))
    }

    fn entry(kind: Kind, name: &str, answer: Answer, millis: u64) -> Entry<'_> {
        Entry {
            kind,
            name,
            answer,
            key: "-",
            millis,
            detail: "-",
        }
    }

    #[test]
    fn a_line_round_trips_and_refuses_what_would_reframe_it() {
        let mut buf = [0; LINE_LIMIT];
        let e = Entry {
            kind: Kind::Cargo,
            name: "cargo test --frozen --manifest-path td-x/Cargo.toml",
            answer: Answer::Pass,
            key: "cargo-binary",
            millis: 1234,
            detail: "compile=1000",
        };
        let text = std::str::from_utf8(line(&e, &mut buf).unwrap()).unwrap();
        assert_eq!(
            text,
            "cargo\tcargo test --frozen --manifest-path td-x/Cargo.toml\tpass\t\
             cargo-binary\t1234\tcompile=1000\tthis\n"
        );
        assert_eq!(parse_line(text.trim_end()), Some(e));
        for name in ["a\tb", "a\nb", "", "a\u{1b}b"] {
            assert!(line(&Entry { name, ..e }, &mut buf).is_none(), "{name:?}");
        }
        for bad in [
            "cargo\tx\tpass\t-\t1\t-",
            "cargo\tx\tpass\t-\t1\t-\tthis\textra",
            "cargo\tx\tpass\t-\t01\t-\tthis",
            "cargo\tx\tmaybe\t-\t1\t-\tthis",
            "cargo\tx\tpass\t-\t1\t-\tmain",
        ] {
            assert!(parse_line(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn the_manifest_names_its_run_and_drops_what_it_cannot_frame() {
        let header = Header {
            tree: "aa",
            against: "bb",
            builder: "cc",
            recorder: "dd",
        };
        let mut buf = [0; LINE_LIMIT];
        let mut entries = Vec::new();
        entries.extend_from_slice(
            line(&entry(Kind::Gate, "store-gc", Answer::Pass, 5), &mut buf).unwrap(),
        );
        entries.extend_from_slice(b"forged\tline\n");
        entries.extend_from_slice(
            line(&entry(Kind::Phase, "gates", Answer::None, 7), &mut buf).unwrap(),
        );
        let mut out = Vec::new();
        let assemble = |limit, header: &Header<'_>, entries: &[u8], out: &mut Vec<u8>| {
            super::assemble(&Alloc::UNLIMITED, limit, header, entries, b"", out)
        };
        assemble(UNNAMED, &header, &entries, &mut out).unwrap();
        let text = std::str::from_utf8(&out).unwrap();
        assert_eq!(
            text,
            "td-ready-manifest 1\ntree aa\nagainst bb\nbuilder cc\nrecorder dd\n\
             phase\tgates\t-\t-\t7\t-\tthis\ngate\tstore-gc\tpass\t-\t5\t-\tthis\nend 2 1\n"
        );
        assert_eq!(header_field(text, "tree"), Some("aa"));
        assert_eq!(header_field(text, "builder"), Some("cc"));
        assert_eq!(entries_of(text).count(), 2);
        let bad = Header {
            tree: "a\nb",
            ..header
        };
        assert!(assemble(UNNAMED, &bad, &entries, &mut Vec::new()).is_err());
        // Past the bound entries are counted, not written.
        let mut many = Vec::new();
        for _ in 0..5000 {
            many.extend_from_slice(
                line(
                    &entry(Kind::Cargo, &"c".repeat(100), Answer::Pass, 1),
                    &mut buf,
                )
                .unwrap(),
            );
        }
        // What failed last, and the run's own time after it, still survive.
        for last in [
            entry(Kind::Gate, "store-gc", Answer::Fail, 1),
            entry(Kind::Phase, "ready", Answer::None, 9),
        ] {
            many.extend_from_slice(line(&last, &mut buf).unwrap());
        }
        let mut out = Vec::new();
        assemble(UNNAMED, &header, &many, &mut out).unwrap();
        assert!(out.len() <= UNNAMED);
        let text = std::str::from_utf8(&out).unwrap();
        let kept = entries_of(text).count();
        assert!(kept < 5002);
        assert!(text.ends_with(&format!("end {kept} {}\n", 5002 - kept)));
        let names: Vec<_> = entries_of(text).map(|e| e.name).take(2).collect();
        assert_eq!(names, ["ready", "store-gc"]);
        // An adapter that takes more gets them all.
        let named = limit(Some("4194304")).unwrap();
        let mut out = Vec::new();
        assemble(named, &header, &many, &mut out).unwrap();
        assert!(out.ends_with(b"\nend 5002 0\n"));
        assert_eq!(limit(None).unwrap(), UNNAMED);
        assert!(limit(Some("")).is_err());
    }

    #[test]
    fn only_the_client_creates_the_run_file() {
        let root = crate::test_temp::TempDir::new("forge-manifest").unwrap();
        let e = entry(Kind::Gate, "g", Answer::Pass, 1);
        assert!(record_at(root.path(), &e).is_err());
        reset(root.path()).unwrap();
        record_at(root.path(), &e).unwrap();
        let long = "g".repeat(FIELD_LIMIT + 1);
        record_at(root.path(), &entry(Kind::Gate, &long, Answer::Fail, 1)).unwrap();
        let mut bytes = Vec::new();
        read_run_file(&Alloc::UNLIMITED, root.path(), ENTRIES, &mut bytes).unwrap();
        assert_eq!(bytes, b"gate\tg\tpass\t-\t1\t-\tthis\n?\n");
        // A new run starts from nothing an earlier one, or its code, left.
        reset(root.path()).unwrap();
        let mut bytes = Vec::new();
        read_run_file(&Alloc::UNLIMITED, root.path(), ENTRIES, &mut bytes).unwrap();
        assert!(bytes.is_empty());
        // One that is longer than what is read says that it goes on.
        let text = "cargo\ta\tpass\t-\t1\t-\tthis\n";
        let whole = text.repeat(ENTRIES_LIMIT / text.len());
        for (more, ends) in [("", text), (text, "\nmore\n")] {
            std::fs::write(root.path().join(ENTRIES), format!("{whole}{more}")).unwrap();
            let mut bytes = Vec::new();
            read_run_file(&Alloc::UNLIMITED, root.path(), ENTRIES, &mut bytes).unwrap();
            assert!(bytes.ends_with(ends.as_bytes()), "{more:?}");
        }
    }

    #[test]
    fn what_a_failed_step_said_last_is_one_line_beside_the_entries() {
        let admission = Alloc::UNLIMITED;
        let said = |output: &[u8]| said_line(&admission, Kind::Cargo, "cargo test a", output);
        assert_eq!(
            said(b"a\n\tb\\n\r\x1b[1m \xce\xbb\xff'end").unwrap(),
            "said\tcargo\tcargo test a\ta\\n\\tb\\\\n\\r\\u{1b}[1m \\u{3bb}\\u{fffd}\\'end\n"
        );
        assert_eq!(said(b"").unwrap(), "said\tcargo\tcargo test a\t\n");
        assert!(said_line(&admission, Kind::Gate, "a\tb", b"").is_err());
        // The end, which may begin inside a character.
        let long = ["é".repeat(LAST_OUTPUT), "end".into()].concat();
        let line = said(long.as_bytes()).unwrap();
        assert!(line.starts_with("said\tcargo\tcargo test a\t\\u{fffd}\\u{e9}"));
        assert!(line.ends_with("\\u{e9}end\n"));
        assert_eq!(line.matches("\\u{e9}").count(), (LAST_OUTPUT - 4) / 2);
        // The longest there is.
        let line = said(&[0xff; LAST_OUTPUT + 1]).unwrap();
        let line = line.strip_suffix('\n').unwrap();
        assert!(said_ok(line.as_bytes()));
        assert!(!said_ok(format!("{line}x").as_bytes()));
    }

    /// As libtest writes it, with what other programs write among it.
    #[test]
    fn what_failed_tests_printed_is_kept_before_the_end() {
        let keep = |output: &str| {
            let mut out = Vec::new();
            kept(&Alloc::UNLIMITED, output.as_bytes(), &mut out).unwrap();
            assert!(out.len() <= LAST_OUTPUT, "{}", out.len());
            String::from_utf8(out).unwrap()
        };
        let noise = "error: test failed, to rerun pass `--lib`\n".repeat(1000);
        let one = "---- a::one stdout ----\n\nthread 'a::one' panicked at a.rs:1:2:\nleft: 1\n\n";
        let closing =
            "\nfailures:\n    a::one\n    b\n\ntest result: FAILED. 1 passed; 2 failed\n\n\
                       error: test failed, to rerun pass `--test x`\n";
        let whole = |two: &str| format!("{noise}\nfailures:\n\n{one}{two}{closing}");
        // A short output stays whole.
        let short = format!("before\nfailures:\n\n{one}{closing}");
        assert_eq!(keep(&short), short);
        assert_eq!(
            keep(&format!("{noise}{one}{closing}")),
            format!("{one}{closing}")
        );
        // What a test printed can look like the list, and can be long.
        let two = format!(
            "---- b stdout ----\nfailures:\n{}\nthread 'b' panicked at b.rs:3:4:\nwhy\n",
            "x".repeat(LAST_OUTPUT)
        );
        let text = keep(&whole(&two));
        assert!(text.starts_with(&format!("{one}---- b stdout ----\nfailures:\nxx")));
        assert!(text.contains(" bytes left out]\nxx"), "{text}");
        assert!(text.ends_with(&format!(
            "\nthread 'b' panicked at b.rs:3:4:\nwhy\n{closing}"
        )));
        assert!(text.len() > LAST_OUTPUT - 2 * LEFT_OUT);
        // So many that some have no room, which it says.
        let many: String = (0..100)
            .map(|n| format!("---- t{n} stdout ----\n{}\nend {n}\n", "y".repeat(3000)))
            .collect();
        let text = keep(&whole(&many));
        assert!(text.starts_with(one) && text.ends_with(closing));
        assert!(text.contains("end 0\n") && !text.contains("end 50\n"));
        let left = (0..100)
            .filter(|n| !text.contains(&format!("---- t{n} stdout")))
            .count();
        let more = format!("[{left} more failed tests' output left out]\n");
        assert!(text.contains(&more), "{text}");
        // Without the list, as of a program that was killed, and without tests.
        assert_eq!(keep(&format!("{noise}{one}")), one);
        let text = keep(&noise);
        assert!(text.len() == LAST_OUTPUT && noise.ends_with(&text));
    }

    /// Code under check can write the run file.
    #[test]
    fn only_what_the_builder_can_have_said_is_copied() {
        let header = Header {
            tree: "aa",
            against: "bb",
            builder: "cc",
            recorder: "dd",
        };
        let assemble = |said: &str| {
            let (limit, mut out) = (4 << 20, Vec::new());
            super::assemble(
                &Alloc::UNLIMITED,
                limit,
                &header,
                b"",
                said.as_bytes(),
                &mut out,
            )
            .unwrap();
            assert!(out.len() <= limit);
            String::from_utf8(out).unwrap()
        };
        let bare = assemble("");
        for bad in [
            "said\tgate\tfail\t-\t1\t-\tthis".to_owned(),
            "said\tgate\tg\ttext\t".to_owned(),
            "said\tgate\tg".to_owned(),
            "said\tsaid\tg\ttext".to_owned(),
            "said\tgate\t\ttext".to_owned(),
            "said\tgate\tg\tλ".to_owned(),
            "gate\tg\tfail\t-\t1\t-\tthis".to_owned(),
            format!("said\tgate\t{}\ttext", "g".repeat(FIELD_LIMIT + 1)),
            format!("said\tgate\tg\t{}", "\\u{".repeat(SAID_LIMIT)),
        ] {
            let bad = bad + "\n";
            assert_eq!(assemble(&bad), bare, "{:.60}", bad);
            let many = bad.repeat((8 << 20) / bad.len());
            assert_eq!(assemble(&many), bare, "{:.60}", bad);
        }
    }

    #[test]
    fn what_steps_said_takes_only_the_room_that_entries_leave() {
        let header = Header {
            tree: "aa",
            against: "bb",
            builder: "cc",
            recorder: "dd",
        };
        let mut buf = [0; LINE_LIMIT];
        let failed = entry(Kind::Gate, "g", Answer::Fail, 1);
        let failed = line(&failed, &mut buf).unwrap();
        let assemble = |limit, entries: &[u8], said: &[u8]| {
            let mut out = Vec::new();
            super::assemble(&Alloc::UNLIMITED, limit, &header, entries, said, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        let bare = assemble(UNNAMED, failed, b"");
        let said = format!(
            "said\tgate\tlong\t{}\nsaid\tgate\tg\ttext\\n\nforged\nsaid\tgate\t\x1b\t\nend 9 9\n",
            "x".repeat(LAST_OUTPUT)
        );
        // Neither what does not fit nor what is no such line is an answer.
        let whole = bare.replace("end ", "said\tgate\tg\ttext\\n\nend ");
        assert_eq!(assemble(LAST_OUTPUT, failed, said.as_bytes()), whole);
        assert!(whole.ends_with("\nend 1 0\n"));
        assert!(assemble(UNNAMED, failed, said.as_bytes()).contains("said\tgate\tlong\tx"));
        let many = failed.repeat(5000);
        let full = assemble(LAST_OUTPUT, &many, b"");
        let beside = assemble(LAST_OUTPUT, &many, said.as_bytes());
        assert!(beside.len() <= LAST_OUTPUT && !full.ends_with(" 0\n"));
        assert_eq!(beside.replace("said\tgate\tg\ttext\\n\n", ""), full);
        assert_eq!(entries_of(&whole).count(), 1);
    }

    #[test]
    fn what_ended_the_check_targets_red_is_recorded() {
        in_both_modes(
            "forge_manifest::tests::what_ended_the_check_targets_red_is_recorded",
            |forge| {
                let root = crate::test_temp::TempDir::new("forge-targets-red").unwrap();
                let root = root.path();
                let read = |name| {
                    let mut bytes = Vec::new();
                    read_run_file(&Alloc::UNLIMITED, root, name, &mut bytes).unwrap();
                    String::from_utf8(bytes).unwrap()
                };
                reset(root).unwrap();
                step(root, RECIPE_TESTS, Answer::Fail, 7, Some(b"exit 101"));
                step(root, STAGE0, Answer::Fail, 8, Some(b"error[E1]"));
                if !forge {
                    assert_eq!(read(ENTRIES) + &read(SAID), "");
                    targets_ended(root, 1, false);
                    assert_eq!(read(ENTRIES), "");
                    return;
                }
                let recorded = "recipe-check\trecipe-rs#0\tfail\t-\t7\t-\tthis\n\
                                gate\tstage0\tfail\t-\t8\t-\tthis\n";
                assert_eq!(read(ENTRIES), recorded);
                assert_eq!(
                    read(SAID),
                    "said\trecipe-check\trecipe-rs#0\texit 101\n\
                     said\tgate\tstage0\terror[E1]\n"
                );
                // So the targets add nothing.
                targets_ended(root, 1, true);
                assert_eq!(read(ENTRIES), recorded);
                // A preflight's failure is not theirs, and a pass is none.
                let none = "gate\tcheck-targets\tfail\t-\t0\t-\tthis\n";
                for (kind, answer, beside, added) in [
                    (Kind::Cargo, Answer::Fail, true, none),
                    (Kind::Cargo, Answer::Fail, false, ""),
                    (Kind::Gate, Answer::Pass, false, none),
                ] {
                    reset(root).unwrap();
                    record(root, &entry(kind, "a", answer, 1));
                    let before = read(ENTRIES);
                    targets_ended(root, 0, beside);
                    assert_eq!(read(ENTRIES), before);
                    targets_ended(root, 3, beside);
                    assert_eq!(read(ENTRIES), before + added);
                    let why = "said\tgate\tcheck-targets\tThe check targets exited 3 and recorded";
                    assert_eq!(read(SAID).starts_with(why), !added.is_empty());
                }
            },
        );
    }

    #[test]
    fn a_steps_output_is_kept_from_its_file() {
        let root = crate::test_temp::TempDir::new("forge-manifest-said").unwrap();
        reset(root.path()).unwrap();
        let log = root.path().join("log");
        std::fs::write(&log, "x".repeat(3 * LAST_OUTPUT) + "end\n").unwrap();
        let read = || {
            let mut bytes = Vec::new();
            read_run_file(&Alloc::UNLIMITED, root.path(), SAID, &mut bytes).unwrap();
            String::from_utf8(bytes).unwrap()
        };
        let mut buf = [0; LAST_OUTPUT];
        let end = end_of(&log, &mut buf).unwrap();
        assert!(end.len() == LAST_OUTPUT && end.ends_with(b"xend\n"));
        assert_eq!(end_of(&log, &mut [0; 4]).unwrap(), b"end\n");
        std::fs::write(&log, "short").unwrap();
        assert_eq!(end_of(&log, &mut buf).unwrap(), b"short");
        // Outside a forge run nothing is kept.
        if !active() {
            said_in(root.path(), Kind::Gate, "g", &log);
            assert!(read().is_empty());
        }
        let line = said_line(&Alloc::UNLIMITED, Kind::Gate, "g", b"text\n").unwrap();
        append(root.path(), SAID, line.as_bytes()).unwrap();
        assert_eq!(read(), "said\tgate\tg\ttext\\n\n");
        reset(root.path()).unwrap();
        assert!(read().is_empty());
    }

    #[test]
    fn cargo_compile_time_comes_from_its_finished_line() {
        let out = b"   Compiling x v0.1.0\n    Finished `test` profile [unoptimized] target(s) in 1m 03s\n     Running x\n";
        assert_eq!(cargo_compile_millis(out), Some(63_000));
        let out = b"    Finished `dev` profile [unoptimized + debuginfo] target(s) in 12.34s\n";
        assert_eq!(cargo_compile_millis(out), Some(12_340));
        assert_eq!(cargo_compile_millis(b"test result: ok\n"), None);
        // A test's own `Finished` line, or a duration past u64, costs only
        // itself.
        let out = b"    Finished `dev` profile in 2s\nFinished setup in /tmp/x\n    Finished `test` profile in 999999999999999999h\n    Finished `release` profile in 1.5s\n";
        assert_eq!(cargo_compile_millis(out), Some(3_500));
    }

    #[test]
    fn only_a_pass_needs_its_manifest() {
        assert_eq!(without_manifest(ExitCode::SUCCESS), ExitCode::from(2));
        assert_eq!(without_manifest(ExitCode::from(1)), ExitCode::from(1));
        assert_eq!(without_manifest(ExitCode::from(2)), ExitCode::from(2));
    }

    #[test]
    fn the_summary_names_phases_shares_and_the_slowest() {
        let mut text =
            String::from("td-ready-manifest 1\ntree aa\nagainst bb\nbuilder cc\nrecorder dd\n");
        text.push_str("phase\tready\t-\t-\t90000\t-\tthis\n");
        text.push_str("phase\tcargo-lanes\t-\t-\t80000\tlanes=4 low-mib=12000\tthis\n");
        text.push_str(
            "cargo\tcargo test a\tpass\tcargo-binary\t40000\tcompile=30000 lane=1 at=5\tthis\n",
        );
        text.push_str("cargo\tcargo test b\tfail\tcargo-binary\t10000\tcompile=10000\tthis\n");
        text.push_str("cargo\tnative c\tpass\t-\t30000\t-\tthis\n");
        text.push_str(
            "recipe-check\tuutils#0\tpass\tk\t20000\tsetup=1.0 key=0.0 lock=0.0 build=15.5 test=3.5\tthis\n",
        );
        text.push_str("end 5 0\n");
        let mut out = Vec::new();
        summarize(&text, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("phase ready") && out.contains(" 90.0s\n"),
            "{out}"
        );
        assert!(out.contains("80.0s lanes=4 low-mib=12000\n"), "{out}");
        assert!(
            out.contains(
                "cargo commands: 3 answered, 80.0s summed, compile 40.0s (80% of the 50.0s reporting it)"
            ),
            "{out}"
        );
        assert!(
            out.contains("recipe checks: 1 answered, 20.0s summed, build 15.5s (77% of the 20.0s reporting it)"),
            "{out}"
        );
        assert!(out.contains("answers: pass 3 fail 1"), "{out}");
        let slow = out.split("slowest:").nth(1).unwrap();
        assert!(slow.find("cargo test a").unwrap() < slow.find("uutils#0").unwrap());
    }
}
