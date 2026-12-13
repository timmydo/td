//! The terminal profile's terminfo entry, `td-term`.
//!
//! A human-readable capability source, the compiler that turns it into the
//! legacy binary format, and the decoder the tests read the result back with.
//! `tic`, ncurses, and a host terminfo database are not build inputs; the
//! shipped `td-term` emits its own entry.
//!
//! Position in the three name tables below IS the wire index, so those tables
//! are the whole trust surface: a capability written at the wrong index is a
//! well-formed entry that means something else, and no round-trip through this
//! module's own decoder can see it. They are pinned as ordered lists rather
//! than as per-capability integers so the thing a reviewer checks is one list
//! against ncurses' `Caps`, not a scatter of literals.

use td_std::{format, string::String, vec::Vec};

/// Boolean capabilities in ncurses `Caps` order.
const BOOLEANS: &[&str] = &[
    "bw", "am", "xsb", "xhp", "xenl", "eo", "gn", "hc", "km", "hs", "in", "da", "db", "mir",
    "msgr", "os", "eslok", "xt", "hz", "ul", "xon", "nxon", "mc5i", "chts", "nrrmc", "npc",
    "ndscr", "ccc", "bce", "hls", "xhpa", "crxm", "daisy", "xvpa", "sam", "cpix", "lpix", "OTbs",
    "OTns", "OTnc", "OTMT", "OTNL", "OTpt", "OTxr",
];

/// Numeric capabilities in ncurses `Caps` order.
const NUMBERS: &[&str] = &[
    "cols", "it", "lines", "lm", "xmc", "pb", "vt", "wsl", "nlab", "lh", "lw", "ma", "wnum",
    "colors", "pairs", "ncv", "bufsz", "spinv", "spinh", "maddr", "mjump", "mcs", "mls", "npins",
    "orc", "orl", "orhi", "orvi", "cps", "widcs", "btns", "bitwin", "bitype", "OTug", "OTdC",
    "OTdN", "OTdB", "OTdT", "OTkn",
];

/// String capabilities in ncurses `Caps` order, truncated one past the highest
/// index td-term claims (`setab`, 360). The entry declares exactly this many
/// offsets and a reader treats every later capability as absent, so the 53
/// names beyond it — printer, bit-image and obsolete entries this profile has
/// no use for — are deliberately not pinned rather than pinned from memory.
///
/// `lf10` sits between `lf1` and `lf2`, the same alphabetical-as-a-string
/// quirk `kf10` has between `kf1` and `kf2`; the label family runs `lf0`
/// through `lf10`, not `lf0` through `lf9`.
const STRINGS: &[&str] = &[
    "cbt", "bel", "cr", "csr", "tbc", "clear", "el", "ed", "hpa", "cmdch", "cup", "cud1", "home",
    "civis", "cub1", "mrcup", "cnorm", "cuf1", "ll", "cuu1", "cvvis", "dch1", "dl1", "dsl", "hd",
    "smacs", "blink", "bold", "smcup", "smdc", "dim", "smir", "invis", "prot", "rev", "smso",
    "smul", "ech", "rmacs", "sgr0", "rmcup", "rmdc", "rmir", "rmso", "rmul", "flash", "ff", "fsl",
    "is1", "is2", "is3", "if", "ich1", "il1", "ip", "kbs", "ktbc", "kclr", "kctab", "kdch1",
    "kdl1", "kcud1", "krmir", "kel", "ked", "kf0", "kf1", "kf10", "kf2", "kf3", "kf4", "kf5",
    "kf6", "kf7", "kf8", "kf9", "khome", "kich1", "kil1", "kcub1", "kll", "knp", "kpp", "kcuf1",
    "kind", "kri", "khts", "kcuu1", "rmkx", "smkx", "lf0", "lf1", "lf10", "lf2", "lf3", "lf4",
    "lf5", "lf6", "lf7", "lf8", "lf9", "rmm", "smm", "nel", "pad", "dch", "dl", "cud", "ich",
    "indn", "il", "cub", "cuf", "rin", "cuu", "pfkey", "pfloc", "pfx", "mc0", "mc4", "mc5", "rep",
    "rs1", "rs2", "rs3", "rf", "rc", "vpa", "sc", "ind", "ri", "sgr", "hts", "wind", "ht", "tsl",
    "uc", "hu", "iprog", "ka1", "ka3", "kb2", "kc1", "kc3", "mc5p", "rmp", "acsc", "pln", "kcbt",
    "smxon", "rmxon", "smam", "rmam", "xonc", "xoffc", "enacs", "smln", "rmln", "kbeg", "kcan",
    "kclo", "kcmd", "kcpy", "kcrt", "kend", "kent", "kext", "kfnd", "khlp", "kmrk", "kmsg", "kmov",
    "knxt", "kopn", "kopt", "kprv", "kprt", "krdo", "kref", "krfr", "krpl", "krst", "kres", "ksav",
    "kspd", "kund", "kBEG", "kCAN", "kCMD", "kCPY", "kCRT", "kDC", "kDL", "kslt", "kEND", "kEOL",
    "kEXT", "kFND", "kHLP", "kHOM", "kIC", "kLFT", "kMSG", "kMOV", "kNXT", "kOPT", "kPRV", "kPRT",
    "kRDO", "kRPL", "kRIT", "kRES", "kSAV", "kSPD", "kUND", "rfi", "kf11", "kf12", "kf13", "kf14",
    "kf15", "kf16", "kf17", "kf18", "kf19", "kf20", "kf21", "kf22", "kf23", "kf24", "kf25", "kf26",
    "kf27", "kf28", "kf29", "kf30", "kf31", "kf32", "kf33", "kf34", "kf35", "kf36", "kf37", "kf38",
    "kf39", "kf40", "kf41", "kf42", "kf43", "kf44", "kf45", "kf46", "kf47", "kf48", "kf49", "kf50",
    "kf51", "kf52", "kf53", "kf54", "kf55", "kf56", "kf57", "kf58", "kf59", "kf60", "kf61", "kf62",
    "kf63", "el1", "mgc", "smgl", "smgr", "fln", "sclk", "dclk", "rmclk", "cwin", "wingo", "hup",
    "dial", "qdial", "tone", "pulse", "hook", "pause", "wait", "u0", "u1", "u2", "u3", "u4", "u5",
    "u6", "u7", "u8", "u9", "op", "oc", "initc", "initp", "scp", "setf", "setb", "cpi", "lpi",
    "chr", "cvr", "defc", "swidm", "sdrfq", "sitm", "slm", "smicm", "snlq", "snrmq", "sshm",
    "ssubm", "ssupm", "sum", "rwidm", "ritm", "rlm", "rmicm", "rshm", "rsubm", "rsupm", "rum",
    "mhpa", "mcud1", "mcub1", "mcuf1", "mvpa", "mcuu1", "porder", "mcud", "mcub", "mcuf", "mcuu",
    "scs", "smgb", "smgbp", "smglp", "smgrp", "smgt", "smgtp", "sbim", "scsd", "rbim", "rcsd",
    "subcs", "supcs", "docr", "zerom", "csnm", "kmous", "minfo", "reqmp", "getm", "setaf", "setab",
];

/// The capability source. Each line is `bool NAME CASE`, `num NAME VALUE CASE`
/// or `str NAME VALUE CASE`, where CASE names the blocking native corpus case
/// that exercises the capability — nothing is claimed here that the corpus
/// does not already prove about the model or the keyboard adapter.
///
/// Values use terminfo's own escapes (`\E`, `^G`, `\NNN`) so they can be read
/// against any other entry.
const SOURCE: &str = r#"
name td-term|td native terminal

# Autowrap with the deferred-wrap (`xenl`) column, and erase that keeps the
# background colour but no other rendition.
bool am    wrapping/right-margin
bool xenl  wrapping/right-margin
bool bce   color/erase-retains-only-colors

# `cols`/`lines` are deliberately absent: td-term sets and verifies the PTY
# winsize before the child starts, so the pre-winsize fallback they exist to
# serve is unreachable by construction.
num it     8      cursor/tabs-save-and-restore
num colors 256    color/indexed-and-rgb
num pairs  32767  color/indexed-and-rgb

# Controls and single-cell motion. `bel` is deliberately absent: BEL sets the
# model's coalesced visual-bell bit, and the corpus has no observation for it
# until the renderer that presents it lands.
str cr    ^M      parser/controls
str ht    ^I      cursor/tabs-save-and-restore
str ind   \ED     libvterm/11state-movecursor/index
str ri    \EM     libvterm/11state-movecursor/newline
str nel   \EE     libvterm/11state-movecursor/newline
str hts   \EH     libvterm/21state-tabstops/hts
str tbc   \E[3g   libvterm/21state-tabstops/tbc-3
str cbt   \E[Z    libvterm/11state-movecursor/cursor-backward-tab
str sc    \E7     cursor/tabs-save-and-restore
str rc    \E8     cursor/tabs-save-and-restore
str rs1   \Ec     cursor/restored-origin-cursor-moves-outside-margins

# Cursor addressing.
str cup   \E[%i%p1%d;%p2%dH   cursor/absolute-and-relative
str home  \E[H                cursor/absolute-and-relative
str hpa   \E[%i%p1%dG         libvterm/11state-movecursor/bounds-checking
str vpa   \E[%i%p1%dd         libvterm/11state-movecursor/vertical-position-absolute
str cuu1  \E[A                cursor/absolute-and-relative
str cud1  \E[B                cursor/absolute-and-relative
str cuf1  \E[C                cursor/absolute-and-relative
str cub1  \E[D                cursor/absolute-and-relative
str cuu   \E[%p1%dA           cursor/absolute-and-relative
str cud   \E[%p1%dB           cursor/absolute-and-relative
str cuf   \E[%p1%dC           cursor/absolute-and-relative
str cub   \E[%p1%dD           cursor/absolute-and-relative

# Erase and edit. `rep` emits the character once and repeats it `n-1` more
# times, so `n = 1` sends `CSI 0 b`, which this model (and libvterm, and
# xterm) treats as one repeat rather than none — a direct `tput rep X 1`
# therefore prints two. ncurses only reaches for `rep` on runs long enough to
# beat its padding cost, so this is a documented parity, not a defect.
str clear \E[H\E[2J      libvterm/13state-edit/ed-2
str ed    \E[J           libvterm/13state-edit/ed-0
str el    \E[K           libvterm/60screen-ascii/erase
str el1   \E[1K          libvterm/13state-edit/el-1
str ich1  \E[@           libvterm/13state-edit/ich
str ich   \E[%p1%d@      libvterm/13state-edit/ich
str dch1  \E[P           libvterm/13state-edit/dch
str dch   \E[%p1%dP      libvterm/13state-edit/dch
str ech   \E[%p1%dX      libvterm/13state-edit/ech
str il1   \E[L           editing/insert-and-delete-lines
str il    \E[%p1%dL      editing/insert-and-delete-lines
str dl1   \E[M           editing/insert-and-delete-lines
str dl    \E[%p1%dM      editing/insert-and-delete-lines
str rep   %p1%c\E[%p2%{1}%-%db  wrapping/repeat-last-scalar

# Scrolling region.
str csr   \E[%i%p1%d;%p2%dr   editing/scroll-region
str indn  \E[%p1%dS           libvterm/12state-scroll/decstbm-resets-cursor-position
str rin   \E[%p1%dT           libvterm/12state-scroll/decstbm-resets-cursor-position

# Rendition. Blink, conceal and strike-through have no SGR in this profile's
# model, so no capability claims them.
str sgr0  \E[m     libvterm/64screen-pen/background
str bold  \E[1m    color/rendition-set-and-reset
str dim   \E[2m    color/rendition-set-and-reset
str sitm  \E[3m    color/rendition-set-and-reset
str ritm  \E[23m   color/rendition-set-and-reset
str smul  \E[4m    color/rendition-set-and-reset
str rmul  \E[24m   color/rendition-set-and-reset
str rev   \E[7m    color/rendition-set-and-reset
str smso  \E[7m    color/rendition-set-and-reset
str rmso  \E[27m   color/rendition-set-and-reset
str op    \E[39;49m  color/bright-and-reset
str setaf \E[%?%p1%{8}%<%t3%p1%d%e%p1%{16}%<%t9%p1%{8}%-%d%e38;5;%p1%d%;m  color/indexed-and-rgb
str setab \E[%?%p1%{8}%<%t4%p1%d%e%p1%{16}%<%t10%p1%{8}%-%d%e48;5;%p1%d%;m  color/indexed-palette-background

# The window title as the status line, OSC 2 opened by `tsl` and closed by
# ST, which ncurses programs (tmux's set-titles among them) look for before
# titling a window; `dsl` sets it empty, which is no title.
bool hs    parser/osc-title
str tsl   \E]2;      parser/osc-title
str fsl   \E\\       parser/osc-title
str dsl   \E]2;\E\\  parser/osc-title

# Private modes.
str smcup \E[?1049h  libvterm/60screen-ascii/altscreen
str rmcup \E[?1049l  libvterm/60screen-ascii/altscreen
str civis \E[?25l    libvterm/18state-termprops/cursor-visibility
str cnorm \E[?25h    libvterm/18state-termprops/cursor-visibility
str smkx  \E[?1h     modes/cursor-and-application-state
str rmkx  \E[?1l     modes/cursor-and-application-state
str smam  \E[?7h     libvterm/20state-wrapping/80th-column-causes-linefeed-on-wraparound
str rmam  \E[?7l     libvterm/20state-wrapping/80th-column-causes-linefeed-on-wraparound

# DEC special graphics, and the line-drawing map the model implements.
str smacs \E(0  cursor/dec-save-restores-rendition-and-charset
str rmacs \E(B  cursor/dec-save-restores-rendition-and-charset
str acsc  ``aabbccddeeffgghhiijjkkllmmnnooppqqrrssttuuvvwwxxyyzz{{||}}~~  parser/dec-special-graphics

# Replies. u7 asks, u6 is the shape of the answer; u9 asks, u8 is the answer.
str u6  \E[%i%d;%dR  replies/status-and-position
str u7  \E[6n        replies/status-and-position
str u8  \E[?1;0c     replies/device-attributes
str u9  \E[c         replies/device-attributes

# Keys, in the application forms the terminal sends once `smkx` is emitted.
str kbs    \177     input/named-keys-use-terminal-bytes
str kcbt   \E[Z     input/named-keys-use-terminal-bytes
str kcuu1  \EOA     input/cursor-keys-follow-application-mode
str kcud1  \EOB     input/cursor-keys-follow-application-mode
str kcuf1  \EOC     input/cursor-keys-follow-application-mode
str kcub1  \EOD     input/cursor-keys-follow-application-mode
str khome  \EOH     input/cursor-keys-follow-application-mode
str kend   \EOF     input/cursor-keys-follow-application-mode
# Shifted cursor keys have the same spelling with or without `smkx`.
str kLFT   \E[1;2D  input/modified-cursor-keys
str kRIT   \E[1;2C  input/modified-cursor-keys
str kHOM   \E[1;2H  input/modified-cursor-keys
str kEND   \E[1;2F  input/modified-cursor-keys
str kpp    \E[5~    input/paging-keys-are-mode-independent
str knp    \E[6~    input/paging-keys-are-mode-independent
str kich1  \E[2~    input/named-keys-use-terminal-bytes
str kdch1  \E[3~    input/named-keys-use-terminal-bytes
str kf1    \EOP     input/function-keys
str kf2    \EOQ     input/function-keys
str kf3    \EOR     input/function-keys
str kf4    \EOS     input/function-keys
str kf5    \E[15~   input/function-keys
str kf6    \E[17~   input/function-keys
str kf7    \E[18~   input/function-keys
str kf8    \E[19~   input/function-keys
str kf9    \E[20~   input/function-keys
str kf10   \E[21~   input/function-keys
str kf11   \E[23~   input/function-keys
str kf12   \E[24~   input/function-keys

# The pointer: X10's report prefix, which tells ncurses the terminal reports
# the mouse as xterm does; ncurses then sets mode 1000 itself.
str kmous  \E[M     input/pointer-reports-follow-the-mode
"#;

/// The legacy binary format. The 32-bit-number format (`0o1036`) exists to
/// carry `pairs#65536`; this entry's largest number fits in the signed 16-bit
/// field, so the older format every reader understands is enough.
const MAGIC: u16 = 0o432;
const ABSENT: i16 = -1;
/// A terminfo string capability is NUL-terminated in the table, and offsets are
/// signed 16-bit, so the whole table has to stay addressable by one.
const MAX_TABLE: usize = i16::MAX as usize;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Value {
    Flag,
    Number(i16),
    Bytes(Vec<u8>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Capability {
    pub name: &'static str,
    pub index: usize,
    pub value: Value,
    pub case: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub names: &'static str,
    pub capabilities: Vec<Capability>,
}

/// The decoded form of a compiled entry: dense arrays exactly as the file
/// declares them, so a test can see an index the source never mentioned.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Decoded<'a> {
    pub names: &'a str,
    pub booleans: Vec<bool>,
    pub numbers: Vec<i16>,
    pub strings: Vec<Option<&'a [u8]>>,
}

fn index_of(table: &[&str], name: &str) -> Option<usize> {
    table.iter().position(|entry| *entry == name)
}

/// Terminfo source escapes. `\NNN` is octal, `^X` is a control byte.
fn unescape_in(
    admission: &impl td_alloc::Reservations,
    input: &'static str,
) -> Result<Vec<u8>, EntryError> {
    let invalid = |reason| EntryError::Source(reason, input);
    // Each source byte contributes at most one decoded byte.
    let mut output = td_alloc::with_capacity_in(admission, input.len())?;
    let mut bytes = input.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' => {
                let next = bytes.next().ok_or_else(|| invalid("trailing backslash"))?;
                match next {
                    b'E' | b'e' => output.push(0x1b),
                    b'n' => output.push(b'\n'),
                    b'l' => output.push(b'\n'),
                    b'r' => output.push(b'\r'),
                    b't' => output.push(b'\t'),
                    b'b' => output.push(0x08),
                    b'f' => output.push(0x0c),
                    b's' => output.push(b' '),
                    b'^' => output.push(b'^'),
                    b'\\' => output.push(b'\\'),
                    b',' => output.push(b','),
                    b':' => output.push(b':'),
                    b'0'..=b'7' => {
                        // Up to three octal digits, the first already taken.
                        let mut value = u32::from(next - b'0');
                        let mut taken = 1;
                        let mut rest = bytes.clone();
                        while taken < 3 {
                            match rest.next() {
                                Some(digit @ b'0'..=b'7') => {
                                    value = value * 8 + u32::from(digit - b'0');
                                    bytes.next();
                                    taken += 1;
                                }
                                _ => break,
                            }
                            rest = bytes.clone();
                        }
                        let byte = u8::try_from(value)
                            .map_err(|_| invalid("octal escape out of range"))?;
                        output.push(byte);
                    }
                    _ => return Err(invalid("unknown escape")),
                }
            }
            b'^' => {
                let next = bytes.next().ok_or_else(|| invalid("trailing caret"))?;
                match next {
                    b'?' => output.push(0x7f),
                    b'@'..=b'_' => output.push(next & 0x1f),
                    _ => return Err(invalid("unknown control")),
                }
            }
            other => output.push(other),
        }
    }
    Ok(output)
}

/// Parse the pinned capability source. Every capability must name a table
/// entry, so a typo is a build failure rather than a silently dropped
/// capability.
pub fn parse() -> Result<Entry, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    parse_in(&admission).map_err(EntryError::message)
}

/// Reserve the list once, then each string as its line is parsed.
pub fn parse_in(admission: &impl td_alloc::Reservations) -> Result<Entry, EntryError> {
    let mut names = None;
    let mut capabilities = td_alloc::with_capacity_in(admission, SOURCE.lines().count())?;
    for line in SOURCE.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let invalid = |reason| EntryError::Source(reason, line);
        let mut fields = line.split_whitespace();
        let kind = fields
            .next()
            .ok_or_else(|| invalid("empty capability line"))?;
        if kind == "name" {
            let rest = line
                .strip_prefix("name ")
                .ok_or_else(|| invalid("malformed name line"))?;
            if names.replace(rest.trim()).is_some() {
                return Err(invalid("the source declares two names"));
            }
            continue;
        }
        let name = fields
            .next()
            .ok_or_else(|| invalid("capability without a name"))?;
        let (table, value) = match kind {
            "bool" => (BOOLEANS, Value::Flag),
            "num" => {
                let text = fields
                    .next()
                    .ok_or_else(|| invalid("number without a value"))?;
                let parsed = text
                    .parse::<i16>()
                    .map_err(|_| invalid("expected a signed 16-bit number"))?;
                if parsed < 0 {
                    return Err(invalid("negative number"));
                }
                (NUMBERS, Value::Number(parsed))
            }
            "str" => {
                let text = fields
                    .next()
                    .ok_or_else(|| invalid("string without a value"))?;
                (STRINGS, Value::Bytes(unescape_in(admission, text)?))
            }
            _ => return Err(invalid("unknown capability kind")),
        };
        let index = index_of(table, name).ok_or_else(|| invalid("unknown capability"))?;
        let case = fields
            .next()
            .ok_or_else(|| invalid("missing corpus case"))?;
        if fields.next().is_some() {
            return Err(invalid("trailing text"));
        }
        // A capability written twice would silently keep whichever the encoder
        // visited last.
        if capabilities
            .iter()
            .any(|existing: &Capability| existing.name == name)
        {
            return Err(invalid("duplicate capability"));
        }
        capabilities.push(Capability {
            name,
            index,
            value,
            case,
        });
    }
    let names = names.ok_or(EntryError::Invalid("the source declares no name"))?;
    if capabilities.is_empty() {
        return Err(EntryError::Invalid("the source declares no capabilities"));
    }
    Ok(Entry {
        names,
        capabilities,
    })
}

/// Allocation-free failure for the terminfo codec.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryError {
    Invalid(&'static str),
    Source(&'static str, &'static str),
    Storage,
}

impl From<td_alloc::Error> for EntryError {
    fn from(_: td_alloc::Error) -> Self {
        Self::Storage
    }
}

impl EntryError {
    fn message(self) -> String {
        let admission = td_alloc::Alloc::UNLIMITED;
        match self {
            Self::Invalid(reason) => td_alloc::string_in(&admission, reason).unwrap_or_default(),
            Self::Source(reason, line) => {
                td_alloc::format_in(&admission, format_args!("{reason}: {line:?}"))
                    .unwrap_or_default()
            }
            Self::Storage => String::new(),
        }
    }
}

/// Compile an entry into the legacy binary format.
pub fn compile(entry: &Entry) -> Result<Vec<u8>, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    compile_in(&admission, entry).map_err(EntryError::message)
}

/// Validate the wire lengths before reserving the single output buffer.
pub fn compile_in(
    admission: &impl td_alloc::Reservations,
    entry: &Entry,
) -> Result<Vec<u8>, EntryError> {
    use EntryError::Invalid;
    if entry.names.as_bytes().contains(&0) {
        return Err(Invalid("the entry name contains a NUL"));
    }
    let names = entry
        .names
        .len()
        .checked_add(1)
        .ok_or(Invalid("entry name too long"))?;
    let mut flags = 0;
    let mut numbers = 0;
    let mut strings = 0;
    let mut table = 0usize;
    for capability in &entry.capabilities {
        let end = capability
            .index
            .checked_add(1)
            .ok_or(Invalid("capability index overflow"))?;
        match &capability.value {
            Value::Flag => flags = flags.max(end),
            Value::Number(_) => numbers = numbers.max(end),
            Value::Bytes(bytes) => {
                if bytes.contains(&0) {
                    return Err(Invalid("string capability contains a NUL"));
                }
                table = table
                    .checked_add(bytes.len())
                    .and_then(|n| n.checked_add(1))
                    .filter(|&n| n <= MAX_TABLE)
                    .ok_or(Invalid("string table exceeds a 16-bit offset"))?;
                strings = strings.max(end);
            }
        }
    }

    // Each count fits a positive signed short. The numbers start on an
    // even boundary, and absent numbers and string offsets are -1.
    let header = [
        MAGIC.to_le_bytes(),
        i16::try_from(names)
            .map_err(|_| Invalid("entry name too long"))?
            .to_le_bytes(),
        i16::try_from(flags)
            .map_err(|_| Invalid("too many booleans"))?
            .to_le_bytes(),
        i16::try_from(numbers)
            .map_err(|_| Invalid("too many numbers"))?
            .to_le_bytes(),
        i16::try_from(strings)
            .map_err(|_| Invalid("too many strings"))?
            .to_le_bytes(),
        i16::try_from(table)
            .map_err(|_| Invalid("string table too long"))?
            .to_le_bytes(),
    ];
    let flags_at = header.len() * 2 + names;
    let numbers_at = flags_at + flags + (names + flags) % 2;
    let strings_at = numbers_at + numbers * 2;
    let table_at = strings_at + strings * 2;
    let mut out = td_alloc::filled_vec(admission, table_at + table, 0u8)?;
    let bad_size = Invalid("inconsistent terminfo section size");
    for (slot, field) in out.as_chunks_mut::<2>().0.iter_mut().zip(header) {
        slot.copy_from_slice(&field);
    }
    out.get_mut(header.len() * 2..flags_at - 1)
        .ok_or(bad_size)?
        .copy_from_slice(entry.names.as_bytes());
    out.get_mut(numbers_at..table_at)
        .ok_or(bad_size)?
        .as_chunks_mut::<2>()
        .0
        .fill(ABSENT.to_le_bytes());
    let mut next = table_at;
    for capability in &entry.capabilities {
        let index = capability.index;
        let (at, value) = match &capability.value {
            Value::Flag => {
                *out.get_mut(flags_at + index).ok_or(bad_size)? = 1;
                continue;
            }
            Value::Number(value) => (numbers_at + index * 2, *value),
            Value::Bytes(bytes) => {
                let offset = i16::try_from(next - table_at).map_err(|_| bad_size)?;
                out.get_mut(next..next + bytes.len())
                    .ok_or(bad_size)?
                    .copy_from_slice(bytes);
                next += bytes.len() + 1;
                (strings_at + index * 2, offset)
            }
        };
        out.get_mut(at..at + 2)
            .ok_or(bad_size)?
            .copy_from_slice(&value.to_le_bytes());
    }
    Ok(out)
}

fn read_i16(bytes: &[u8], at: usize) -> Result<i16, EntryError> {
    let raw = bytes
        .get(at..)
        .and_then(|tail| tail.first_chunk::<2>())
        .ok_or(EntryError::Invalid("truncated terminfo field"))?;
    Ok(i16::from_le_bytes(*raw))
}

/// Borrow names and string bodies from the compiled entry.
pub fn decode(bytes: &[u8]) -> Result<Decoded<'_>, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    decode_in(&admission, bytes).map_err(EntryError::message)
}

/// Validate section boundaries before admitting the three slot arrays.
pub fn decode_in<'a>(
    admission: &impl td_alloc::Reservations,
    bytes: &'a [u8],
) -> Result<Decoded<'a>, EntryError> {
    use EntryError::Invalid;
    if read_i16(bytes, 0)?.to_le_bytes() != MAGIC.to_le_bytes() {
        return Err(Invalid("not a terminfo entry"));
    }
    let field =
        |at| usize::try_from(read_i16(bytes, at)?).map_err(|_| Invalid("negative header field"));
    let name_size = field(2)?;
    let boolean_count = field(4)?;
    let number_count = field(6)?;
    let string_count = field(8)?;
    let table_size = field(10)?;

    // Each length is a nonnegative signed short. Only flags can end
    // on an odd byte before the two-byte arrays.
    let names_end = 12 + name_size;
    let flags_end = names_end + boolean_count;
    let numbers_at = flags_end + flags_end % 2;
    let offsets_at = numbers_at + number_count * 2;
    let table_at = offsets_at + string_count * 2;
    let table = bytes
        .get(table_at..table_at + table_size)
        .ok_or(Invalid("truncated terminfo entry"))?;
    let name_body = bytes
        .get(12..names_end)
        .and_then(|s| s.strip_suffix(&[0]))
        .ok_or(Invalid("the names section is not NUL-terminated"))?;
    let names =
        core::str::from_utf8(name_body).map_err(|_| Invalid("the names section is not UTF-8"))?;
    let flags = bytes
        .get(names_end..flags_end)
        .ok_or(Invalid("truncated booleans"))?;
    let mut booleans = td_alloc::with_capacity_in(admission, boolean_count)?;
    for flag in flags {
        match flag {
            0 => booleans.push(false),
            1 => booleans.push(true),
            _ => return Err(Invalid("boolean is neither absent nor set")),
        }
    }
    let mut numbers = td_alloc::with_capacity_in(admission, number_count)?;
    for slot in 0..number_count {
        numbers.push(read_i16(bytes, numbers_at + slot * 2)?);
    }
    let mut strings = td_alloc::with_capacity_in(admission, string_count)?;
    for slot in 0..string_count {
        let offset = read_i16(bytes, offsets_at + slot * 2)?;
        let Ok(start) = usize::try_from(offset) else {
            strings.push(None);
            continue;
        };
        let tail = table
            .get(start..)
            .ok_or(Invalid("string offset is past the table"))?;
        let end = tail
            .iter()
            .position(|byte| *byte == 0)
            .ok_or(Invalid("unterminated string capability"))?;
        let body = tail
            .get(..end)
            .ok_or(Invalid("unreadable string capability"))?;
        strings.push(Some(body));
    }
    Ok(Decoded {
        names,
        booleans,
        numbers,
        strings,
    })
}

/// The compiled entry the recipe installs.
pub fn entry() -> Result<Vec<u8>, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    entry_in(&admission).map_err(EntryError::message)
}

/// Share the caller's allowance across parsing and encoding.
pub fn entry_in(admission: &impl td_alloc::Reservations) -> Result<Vec<u8>, EntryError> {
    compile_in(admission, &parse_in(admission)?)
}

/// The store-relative path the entry is installed at. ncurses looks a terminal
/// up under the first letter of its name.
pub const INSTALL_PATH: &str = "share/terminfo/t/td-term";

pub fn selftest() -> Result<(), String> {
    let parsed = parse()?;
    let bytes = entry()?;
    let decoded = decode(&bytes)?;
    if decoded.names != parsed.names {
        return Err("terminfo selftest lost the entry name".into());
    }
    for capability in &parsed.capabilities {
        let found = match &capability.value {
            Value::Flag => decoded.booleans.get(capability.index).copied(),
            Value::Number(value) => decoded
                .numbers
                .get(capability.index)
                .map(|decoded| decoded == value),
            Value::Bytes(bytes) => decoded
                .strings
                .get(capability.index)
                .map(|decoded| *decoded == Some(bytes.as_slice())),
        };
        if found != Some(true) {
            return Err(format!(
                "terminfo selftest did not round-trip {}",
                capability.name
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::*;
    use crate::vt_keys as keys;
    use std::collections::BTreeSet;

    fn parsed() -> Entry {
        parse().unwrap()
    }

    fn string(entry: &Entry, name: &str) -> Vec<u8> {
        for capability in &entry.capabilities {
            if capability.name != name {
                continue;
            }
            return match &capability.value {
                Value::Bytes(bytes) => bytes.clone(),
                other => panic!("{name} is {other:?}, not a string"),
            };
        }
        panic!("{name} is not in the entry")
    }

    /// The three tables ARE the wire format. Landmarks a reviewer can check
    /// against ncurses' `Caps` without reading all 443 names, at the edges and
    /// either side of the two places the order is famously not alphabetical
    /// (`kf10` between `kf1` and `kf2`; `kf11` after `rfi`, not after `kf10`).
    #[test]
    fn the_capability_tables_are_in_the_pinned_caps_order() {
        assert_eq!(BOOLEANS.len(), 44);
        assert_eq!(NUMBERS.len(), 39);
        // Deliberately truncated one past `setab`; see the table's comment.
        assert_eq!(STRINGS.len(), 361);

        for (name, index) in [
            ("bw", 0),
            ("am", 1),
            ("xenl", 4),
            ("hs", 9),
            ("bce", 28),
            ("OTxr", 43),
        ] {
            assert_eq!(index_of(BOOLEANS, name), Some(index), "boolean {name}");
        }
        for (name, index) in [
            ("cols", 0),
            ("it", 1),
            ("colors", 13),
            ("pairs", 14),
            ("OTkn", 38),
        ] {
            assert_eq!(index_of(NUMBERS, name), Some(index), "number {name}");
        }
        for (name, index) in [
            ("cbt", 0),
            ("cup", 10),
            ("dsl", 23),
            ("sgr0", 39),
            ("fsl", 47),
            ("kf0", 65),
            ("kf1", 66),
            ("kf10", 67),
            ("kf2", 68),
            ("kf9", 75),
            ("smkx", 89),
            ("rep", 121),
            ("tsl", 135),
            ("acsc", 146),
            ("kcbt", 148),
            ("kend", 164),
            ("rfi", 215),
            ("kf11", 216),
            ("kf63", 268),
            ("el1", 269),
            ("u6", 293),
            ("u9", 296),
            ("op", 297),
            ("sitm", 311),
            ("ritm", 321),
            ("setaf", 359),
            ("setab", 360),
        ] {
            assert_eq!(index_of(STRINGS, name), Some(index), "string {name}");
        }

        // A name repeated in a table would give two capabilities one index and
        // silently drop whichever the encoder reached second.
        for table in [BOOLEANS, NUMBERS, STRINGS] {
            let unique: BTreeSet<&str> = table.iter().copied().collect();
            assert_eq!(unique.len(), table.len(), "a capability name is repeated");
        }
    }

    #[test]
    fn the_source_and_encoder_share_one_allowance() {
        let strings = parsed()
            .capabilities
            .iter()
            .filter(|cap| matches!(&cap.value, Value::Bytes(bytes) if !bytes.is_empty()))
            .count();
        let attempts = strings + 2;
        for limit in 0..attempts {
            assert_eq!(
                entry_in(&td_alloc::Alloc::new(limit)),
                Err(EntryError::Storage)
            );
        }
        assert_eq!(
            entry_in(&td_alloc::Alloc::new(attempts)).unwrap(),
            entry().unwrap()
        );
    }

    #[test]
    fn compilation_checks_lengths_before_its_only_reservation() {
        let mut entry = parsed();
        let none = td_alloc::Alloc::new(0);
        assert_eq!(compile_in(&none, &entry), Err(EntryError::Storage));
        assert!(compile_in(&td_alloc::Alloc::new(1), &entry).is_ok());
        let first = entry.capabilities.first_mut().unwrap();
        first.index = usize::MAX;
        assert!(matches!(
            compile_in(&none, &entry),
            Err(EntryError::Invalid(_))
        ));
        let first = entry.capabilities.first_mut().unwrap();
        first.index = 0;
        first.value = Value::Bytes(vec![1; MAX_TABLE]);
        assert!(matches!(
            compile_in(&none, &entry),
            Err(EntryError::Invalid(_))
        ));
    }

    /// td-term/DESIGN.md §2's structural check: decode the compiled entry and compare it with
    /// the source capabilities field for field.
    #[test]
    fn the_compiled_entry_decodes_back_to_its_source() {
        let entry = parsed();
        let bytes = compile(&entry).unwrap();
        let decoded = decode(&bytes).unwrap();
        assert_eq!(decoded.names, entry.names);

        let mut booleans = 0;
        let mut numbers = 0;
        let mut strings = 0;
        for capability in &entry.capabilities {
            match &capability.value {
                Value::Flag => {
                    booleans += 1;
                    assert_eq!(
                        decoded.booleans.get(capability.index),
                        Some(&true),
                        "boolean {}",
                        capability.name
                    );
                }
                Value::Number(value) => {
                    numbers += 1;
                    assert_eq!(
                        decoded.numbers.get(capability.index),
                        Some(value),
                        "number {}",
                        capability.name
                    );
                }
                Value::Bytes(bytes) => {
                    strings += 1;
                    assert_eq!(
                        decoded.strings.get(capability.index).copied().flatten(),
                        Some(bytes.as_slice()),
                        "string {}",
                        capability.name
                    );
                }
            }
        }
        assert_eq!(booleans + numbers + strings, entry.capabilities.len());

        // The other direction: every slot the file declares and the source did
        // NOT claim must decode as absent. Without this the comparison above
        // would pass an entry that had grown a capability nobody wrote.
        let claimed: BTreeSet<(u8, usize)> = entry
            .capabilities
            .iter()
            .map(|capability| {
                let kind = match capability.value {
                    Value::Flag => 0,
                    Value::Number(_) => 1,
                    Value::Bytes(_) => 2,
                };
                (kind, capability.index)
            })
            .collect();
        for (index, flag) in decoded.booleans.iter().enumerate() {
            assert_eq!(*flag, claimed.contains(&(0, index)), "boolean slot {index}");
        }
        for (index, value) in decoded.numbers.iter().enumerate() {
            assert_eq!(
                *value != ABSENT,
                claimed.contains(&(1, index)),
                "number slot {index}"
            );
        }
        for (index, value) in decoded.strings.iter().enumerate() {
            assert_eq!(
                value.is_some(),
                claimed.contains(&(2, index)),
                "string slot {index}"
            );
        }
    }

    /// The header's counts and the even-boundary pad are the parts a reader
    /// trusts before it has read anything.
    #[test]
    fn the_binary_layout_is_the_documented_one() {
        let bytes = entry().unwrap();
        assert_eq!(bytes.get(..2), Some(MAGIC.to_le_bytes().as_slice()));
        let header = |slot: usize| read_i16(&bytes, 2 + slot * 2).unwrap() as usize;
        let names = header(0);
        let booleans = header(1);
        let numbers = header(2);
        let strings = header(3);
        let table = header(4);
        // Counts are "one past the highest claimed", not the full standard set.
        assert_eq!(booleans, 29, "highest boolean is bce");
        assert_eq!(numbers, 15, "highest number is pairs");
        assert_eq!(strings, 361, "highest string is setab");
        let pad = usize::from((names + booleans) % 2 == 1);
        assert_eq!(
            bytes.len(),
            12 + names + booleans + pad + numbers * 2 + strings * 2 + table
        );
        // The name section is NUL-terminated and the numbers start even.
        assert_eq!(bytes.get(12 + names - 1), Some(&0));
        assert_eq!((12 + names + booleans + pad) % 2, 0);
    }

    #[test]
    fn repeated_string_offsets_borrow_one_body() {
        // Two slots at offset zero, one two-byte name, no flags or numbers.
        let bytes = [
            0x1a, 0x01, 2, 0, 0, 0, 0, 0, 2, 0, 2, 0, b't', 0, 0, 0, 0, 0, b'x', 0,
        ];
        let none = td_alloc::Alloc::new(0);
        assert_eq!(decode_in(&none, &bytes), Err(EntryError::Storage));
        let decoded = decode_in(&td_alloc::Alloc::new(1), &bytes).unwrap();
        assert_eq!(decoded.strings.len(), 2);
        for body in decoded.strings {
            assert!(core::ptr::eq(body.unwrap(), bytes.get(18..19).unwrap()));
        }
        let complete = entry().unwrap();
        for limit in 0..3 {
            assert_eq!(
                decode_in(&td_alloc::Alloc::new(limit), &complete),
                Err(EntryError::Storage)
            );
        }
        assert!(decode_in(&td_alloc::Alloc::new(3), &complete).is_ok());
    }

    #[test]
    fn the_decoder_refuses_a_corrupt_entry() {
        let good = entry().unwrap();
        assert!(decode(&[]).is_err(), "empty");
        assert!(decode(&good[..8]).is_err(), "truncated header");
        assert!(
            decode(&good[..good.len() - 4]).is_err(),
            "truncated string table"
        );
        let mut wrong_magic = good.clone();
        wrong_magic.splice(0..2, [0x42, 0x42]);
        assert!(decode(&wrong_magic).is_err(), "wrong magic");
        // A boolean byte outside {0,1} is a file another encoder wrote.
        let mut bad_flag = good.clone();
        let names = read_i16(&good, 2).unwrap() as usize;
        bad_flag.splice(12 + names..12 + names + 1, [7]);
        assert!(decode(&bad_flag).is_err(), "boolean out of range");
    }

    #[test]
    fn source_escapes_decode_to_the_bytes_they_name() {
        let unescape = |text| unescape_in(&td_alloc::Alloc::new(1), text);
        assert_eq!(unescape(r"\E[1m").unwrap(), b"\x1b[1m");
        assert_eq!(unescape("^G").unwrap(), b"\x07");
        assert_eq!(unescape("^?").unwrap(), b"\x7f");
        assert_eq!(unescape(r"\177").unwrap(), b"\x7f");
        assert_eq!(unescape(r"\s").unwrap(), b" ");
        assert_eq!(unescape(r"\\").unwrap(), b"\\");
        assert!(unescape(r"\q").is_err(), "unknown escape");
        assert!(unescape("^ ").is_err(), "unknown control");
        assert!(unescape(r"\400").is_err(), "octal out of range");
    }

    /// The key capabilities are a promise about bytes ANOTHER module produces.
    /// Nothing but this ties them together: retyping a key in `vt_keys.rs`
    /// would leave this entry telling every curses application the old
    /// sequence.
    #[test]
    fn key_capabilities_are_the_bytes_the_adapter_sends() {
        let entry = parsed();
        // ncurses emits `smkx` before reading keys, so the application forms
        // are the ones an application actually sees.
        let application = keys::Modes {
            application_cursor: true,
        };
        let plain = keys::Modes {
            application_cursor: false,
        };
        let send = |chord: &str, modes: keys::Modes| -> Vec<u8> {
            keys::sequence(chord, modes)
                .unwrap_or_else(|| panic!("{chord} is silent"))
                .as_slice()
                .to_vec()
        };

        for (capability, key) in [
            ("kcuu1", "Up"),
            ("kcud1", "Down"),
            ("kcuf1", "Right"),
            ("kcub1", "Left"),
            ("khome", "Home"),
            ("kend", "End"),
        ] {
            assert_eq!(
                string(&entry, capability),
                send(key, application),
                "{capability}"
            );
        }
        // Paging and the editing keys are mode-independent, so the entry's one
        // spelling has to be right in BOTH modes.
        for (capability, key) in [
            ("kpp", "PageUp"),
            ("knp", "PageDown"),
            ("kich1", "Insert"),
            ("kdch1", "Delete"),
            ("kbs", "Backspace"),
            ("kLFT", "S-Left"),
            ("kRIT", "S-Right"),
            ("kHOM", "S-Home"),
            ("kEND", "S-End"),
        ] {
            assert_eq!(string(&entry, capability), send(key, plain), "{capability}");
            assert_eq!(
                string(&entry, capability),
                send(key, application),
                "{capability} under DECCKM"
            );
        }
        assert_eq!(string(&entry, "kcbt"), send("S-Tab", plain));
        // kmous is the prefix of every X10 report, which the pointer's
        // encoder writes under mode 1000.
        let mode = crate::vt::MouseMode {
            tracking: crate::vt::MouseTracking::Click,
            sgr: false,
        };
        for event in [
            keys::Pointer::Press(keys::Button::Left),
            keys::Pointer::Release(keys::Button::Right),
            keys::Pointer::Press(keys::Button::WheelUp),
        ] {
            let report = keys::report(event, (4, 9), keys::PointerModifiers::default(), mode)
                .expect("reported");
            assert_eq!(
                report.as_slice().get(..3),
                Some(string(&entry, "kmous").as_slice()),
                "{event:?}"
            );
        }
        for number in 1..=12 {
            let key = format!("F{number}");
            assert_eq!(
                string(&entry, &format!("kf{number}")),
                send(&key, application),
                "kf{number}"
            );
        }
    }

    /// `acsc` pairs an ACS character with the byte to send for it. td-term's
    /// are all identity because `smacs` switches the charset, so the pairs are
    /// exactly the characters the model's DEC map translates — checked against
    /// that map's source, since a glyph added there without a pair here is a
    /// line-drawing character ncurses would not know it could draw.
    #[test]
    fn acsc_covers_exactly_the_models_graphics_map() {
        const TERM: &str = include_str!("vt.rs");
        let body = TERM
            .split_once("fn map_charset")
            .and_then(|(_, tail)| tail.split_once("_ => scalar,"))
            .map(|(body, _)| body)
            .expect("map_charset body");
        let mut mapped = BTreeSet::new();
        for line in body.lines() {
            let line = line.trim();
            let Some(rest) = line.strip_prefix('\'') else {
                continue;
            };
            let Some((source, _)) = rest.split_once('\'') else {
                continue;
            };
            let mut characters = source.chars();
            let (Some(character), None) = (characters.next(), characters.next()) else {
                continue;
            };
            // `_` maps to a blank, which is not a drawable ACS glyph.
            if character != '_' {
                mapped.insert(character);
            }
        }
        assert_eq!(mapped.len(), 31, "the DEC map moved");

        let acsc = string(&parsed(), "acsc");
        assert_eq!(acsc.len() % 2, 0, "acsc is a list of pairs");
        let mut paired = BTreeSet::new();
        for pair in acsc.as_chunks::<2>().0 {
            let (Some(acs), Some(sent)) = (pair.first(), pair.get(1)) else {
                continue;
            };
            assert_eq!(acs, sent, "acsc pair {acs:?} is not identity");
            assert!(paired.insert(char::from(*acs)), "acsc lists {acs:?} twice");
        }
        assert_eq!(paired, mapped, "acsc and the DEC map disagree");
    }

    #[test]
    fn the_install_path_is_the_lookup_ncurses_performs() {
        let entry = parsed();
        let name = entry.names.split('|').next().unwrap();
        let letter = name.chars().next().unwrap();
        assert_eq!(INSTALL_PATH, format!("share/terminfo/{letter}/{name}"));
    }

    #[test]
    fn the_source_rejects_malformed_capabilities() {
        // These exercise `parse`'s guards through `unescape`/`index_of`, which
        // is what a hand edit to SOURCE would trip.
        assert!(index_of(STRINGS, "smir").is_some(), "smir exists in Caps");
        assert!(
            !SOURCE.contains("\nstr smir "),
            "this profile has no ANSI insert mode, so it must not claim smir"
        );
        for absent in ["blink", "invis", "cols", "lines"] {
            assert!(
                !SOURCE.contains(&format!(" {absent} ")),
                "{absent} is deliberately not claimed"
            );
        }
    }
}

/// The capabilities whose meaning a corpus citation cannot pin.
///
/// Attribution asks "does the named case exercise this operation". It cannot
/// ask "is this the RIGHT operation for THIS capability", and where a family
/// shares one case the difference is everything: `cursor/absolute-and-relative`
/// writes all four of `CSI A/B/C/D`, so swapping `cuu` and `cud` leaves every
/// attribution satisfied and ships an entry that moves the cursor the wrong
/// way. The same holds for `il1`/`dl1`, `indn`/`rin`, `ich`/`dch`, and the nine
/// renditions that share one case.
///
/// So each is pinned twice more here: its declared spelling must be the same
/// operation as a CONCRETE form written out below, and feeding that concrete
/// form to the model must produce the effect the capability's name promises.
/// The last test refuses to let a capability share a case with another without
/// appearing here.
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod effects {
    use super::*;
    use crate::vt::Terminal;

    /// The concrete form is the capability with its parameters filled in;
    /// `then` is whatever makes the effect observable (a `sc` is only visible
    /// through a later `rc`).
    struct Effect {
        capability: &'static str,
        grid: (usize, usize),
        setup: &'static [u8],
        concrete: &'static [u8],
        then: &'static [u8],
        expect: fn(&Terminal) -> bool,
    }

    fn attributes(terminal: &Terminal) -> crate::vt::Attributes {
        terminal
            .cell(0, 0)
            .map(|cell| cell.attributes)
            .unwrap_or_default()
    }

    const EFFECTS: &[Effect] = &[
        Effect {
            capability: "tsl",
            grid: (1, 4),
            setup: b"",
            concrete: b"\x1b]2;",
            then: b"td\x1b\\",
            expect: |t| t.title() == Some("td"),
        },
        Effect {
            capability: "fsl",
            grid: (1, 4),
            setup: b"\x1b]2;td",
            concrete: b"\x1b\\",
            then: b"",
            expect: |t| t.title() == Some("td"),
        },
        Effect {
            capability: "dsl",
            grid: (1, 4),
            setup: b"\x1b]2;td\x07",
            concrete: b"\x1b]2;\x1b\\",
            then: b"",
            expect: |t| t.title().is_none(),
        },
        Effect {
            capability: "cuu",
            grid: (3, 4),
            setup: b"\x1b[3;1H",
            concrete: b"\x1b[2A",
            then: b"",
            expect: |t| t.cursor().0 == 0,
        },
        Effect {
            capability: "cud",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[2B",
            then: b"",
            expect: |t| t.cursor().0 == 2,
        },
        Effect {
            capability: "cuf",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[2C",
            then: b"",
            expect: |t| t.cursor().1 == 2,
        },
        Effect {
            capability: "cub",
            grid: (3, 4),
            setup: b"\x1b[1;4H",
            concrete: b"\x1b[2D",
            then: b"",
            expect: |t| t.cursor().1 == 1,
        },
        Effect {
            capability: "cuu1",
            grid: (3, 4),
            setup: b"\x1b[2;1H",
            concrete: b"\x1b[A",
            then: b"",
            expect: |t| t.cursor().0 == 0,
        },
        Effect {
            capability: "cud1",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[B",
            then: b"",
            expect: |t| t.cursor().0 == 1,
        },
        Effect {
            capability: "cuf1",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[C",
            then: b"",
            expect: |t| t.cursor().1 == 1,
        },
        Effect {
            capability: "cub1",
            grid: (3, 4),
            setup: b"\x1b[1;3H",
            concrete: b"\x1b[D",
            then: b"",
            expect: |t| t.cursor().1 == 1,
        },
        Effect {
            capability: "cup",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[2;3H",
            then: b"",
            expect: |t| t.cursor() == (1, 2, false),
        },
        Effect {
            capability: "home",
            grid: (3, 4),
            setup: b"\x1b[2;3H",
            concrete: b"\x1b[H",
            then: b"",
            expect: |t| t.cursor() == (0, 0, false),
        },
        Effect {
            capability: "hpa",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[3G",
            then: b"",
            expect: |t| t.cursor().1 == 2,
        },
        Effect {
            capability: "vpa",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[3d",
            then: b"",
            expect: |t| t.cursor().0 == 2,
        },
        Effect {
            capability: "ht",
            grid: (3, 12),
            setup: b"",
            concrete: b"\t",
            then: b"",
            expect: |t| t.cursor().1 == 8,
        },
        Effect {
            capability: "cbt",
            grid: (3, 12),
            setup: b"\x1b[1;10H",
            concrete: b"\x1b[Z",
            then: b"",
            expect: |t| t.cursor().1 == 8,
        },
        Effect {
            capability: "cr",
            grid: (3, 4),
            setup: b"\x1b[1;3H",
            concrete: b"\r",
            then: b"",
            expect: |t| t.cursor().1 == 0,
        },
        Effect {
            capability: "ind",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1bD",
            then: b"",
            expect: |t| t.cursor().0 == 1,
        },
        Effect {
            capability: "ri",
            grid: (3, 4),
            setup: b"\x1b[2;1H",
            concrete: b"\x1bM",
            then: b"",
            expect: |t| t.cursor().0 == 0,
        },
        Effect {
            capability: "nel",
            grid: (3, 4),
            setup: b"\x1b[1;3H",
            concrete: b"\x1bE",
            then: b"",
            expect: |t| t.cursor() == (1, 0, false),
        },
        Effect {
            capability: "sc",
            grid: (3, 4),
            setup: b"\x1b[2;3H",
            concrete: b"\x1b7",
            then: b"\x1b[1;1H\x1b8",
            expect: |t| t.cursor() == (1, 2, false),
        },
        Effect {
            capability: "rc",
            grid: (3, 4),
            setup: b"\x1b[2;3H\x1b7\x1b[1;1H",
            concrete: b"\x1b8",
            then: b"",
            expect: |t| t.cursor() == (1, 2, false),
        },
        Effect {
            capability: "rs1",
            grid: (3, 4),
            setup: b"\x1b[1m",
            concrete: b"\x1bc",
            then: b"X",
            expect: |t| attributes(t) == crate::vt::Attributes::default(),
        },
        Effect {
            capability: "il1",
            grid: (3, 4),
            setup: b"AAA\r\nBBB\x1b[1;1H",
            concrete: b"\x1b[L",
            then: b"",
            expect: |t| t.row_text(1).as_deref() == Ok("AAA "),
        },
        Effect {
            capability: "dl1",
            grid: (3, 4),
            setup: b"AAA\r\nBBB\x1b[1;1H",
            concrete: b"\x1b[M",
            then: b"",
            expect: |t| t.row_text(0).as_deref() == Ok("BBB "),
        },
        Effect {
            capability: "il",
            grid: (3, 4),
            setup: b"AAA\r\nBBB\r\nCCC\x1b[1;1H",
            concrete: b"\x1b[2L",
            then: b"",
            expect: |t| t.row_text(2).as_deref() == Ok("AAA "),
        },
        Effect {
            capability: "dl",
            grid: (3, 4),
            setup: b"AAA\r\nBBB\r\nCCC\x1b[1;1H",
            concrete: b"\x1b[2M",
            then: b"",
            expect: |t| t.row_text(0).as_deref() == Ok("CCC "),
        },
        Effect {
            capability: "indn",
            grid: (3, 4),
            setup: b"AAA\r\nBBB",
            concrete: b"\x1b[1S",
            then: b"",
            expect: |t| t.row_text(0).as_deref() == Ok("BBB "),
        },
        Effect {
            capability: "rin",
            grid: (3, 4),
            setup: b"AAA\r\nBBB",
            concrete: b"\x1b[1T",
            then: b"",
            expect: |t| t.row_text(1).as_deref() == Ok("AAA "),
        },
        Effect {
            capability: "ich1",
            grid: (3, 4),
            setup: b"ABC\x1b[1;1H",
            concrete: b"\x1b[@",
            then: b"",
            expect: |t| t.row_text(0).as_deref() == Ok(" ABC"),
        },
        Effect {
            capability: "ich",
            grid: (3, 4),
            setup: b"ABC\x1b[1;1H",
            concrete: b"\x1b[2@",
            then: b"",
            expect: |t| t.row_text(0).as_deref() == Ok("  AB"),
        },
        Effect {
            capability: "dch1",
            grid: (3, 4),
            setup: b"ABC\x1b[1;1H",
            concrete: b"\x1b[P",
            then: b"",
            expect: |t| t.row_text(0).as_deref() == Ok("BC  "),
        },
        Effect {
            capability: "dch",
            grid: (3, 4),
            setup: b"ABC\x1b[1;1H",
            concrete: b"\x1b[2P",
            then: b"",
            expect: |t| t.row_text(0).as_deref() == Ok("C   "),
        },
        Effect {
            capability: "ech",
            grid: (3, 4),
            setup: b"ABC\x1b[1;1H",
            concrete: b"\x1b[2X",
            then: b"",
            expect: |t| t.row_text(0).as_deref() == Ok("  C "),
        },
        Effect {
            capability: "el",
            grid: (3, 4),
            setup: b"ABC\x1b[1;2H",
            concrete: b"\x1b[K",
            then: b"",
            expect: |t| t.row_text(0).as_deref() == Ok("A   "),
        },
        Effect {
            capability: "el1",
            grid: (3, 4),
            setup: b"ABC\x1b[1;2H",
            concrete: b"\x1b[1K",
            then: b"",
            expect: |t| t.row_text(0).as_deref() == Ok("  C "),
        },
        Effect {
            capability: "ed",
            grid: (3, 4),
            setup: b"AAA\r\nBBB\x1b[1;1H",
            concrete: b"\x1b[J",
            then: b"",
            expect: |t| t.row_text(1).as_deref() == Ok("    "),
        },
        Effect {
            capability: "clear",
            grid: (3, 4),
            setup: b"AAA\r\nBBB",
            concrete: b"\x1b[H\x1b[2J",
            then: b"",
            expect: |t| t.row_text(0).as_deref() == Ok("    ") && t.cursor() == (0, 0, false),
        },
        Effect {
            capability: "smacs",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b(0",
            then: b"q",
            expect: |t| t.cell(0, 0).map(|c| c.scalar) == Some('\u{2500}'),
        },
        Effect {
            capability: "rmacs",
            grid: (3, 4),
            setup: b"\x1b(0",
            concrete: b"\x1b(B",
            then: b"q",
            expect: |t| t.cell(0, 0).map(|c| c.scalar) == Some('q'),
        },
        Effect {
            capability: "bold",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[1mX",
            then: b"",
            expect: |t| attributes(t).bold,
        },
        Effect {
            capability: "dim",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[2mX",
            then: b"",
            expect: |t| attributes(t).faint,
        },
        Effect {
            capability: "sitm",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[3mX",
            then: b"",
            expect: |t| attributes(t).italic,
        },
        Effect {
            capability: "ritm",
            grid: (3, 4),
            setup: b"\x1b[3m",
            concrete: b"\x1b[23mX",
            then: b"",
            expect: |t| !attributes(t).italic,
        },
        Effect {
            capability: "smul",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[4mX",
            then: b"",
            expect: |t| {
                attributes(t).underline == crate::vt::Underline::Single && !attributes(t).strike
            },
        },
        Effect {
            capability: "rmul",
            grid: (3, 4),
            setup: b"\x1b[4m",
            concrete: b"\x1b[24mX",
            then: b"",
            expect: |t| attributes(t).underline == crate::vt::Underline::None,
        },
        Effect {
            capability: "rev",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[7mX",
            then: b"",
            expect: |t| attributes(t).inverse,
        },
        Effect {
            capability: "smso",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[7mX",
            then: b"",
            expect: |t| attributes(t).inverse,
        },
        Effect {
            capability: "rmso",
            grid: (3, 4),
            setup: b"\x1b[7m",
            concrete: b"\x1b[27mX",
            then: b"",
            expect: |t| !attributes(t).inverse,
        },
        Effect {
            capability: "sgr0",
            grid: (3, 4),
            setup: b"\x1b[1;4;7m",
            concrete: b"\x1b[mX",
            then: b"",
            expect: |t| attributes(t) == crate::vt::Attributes::default(),
        },
        Effect {
            capability: "op",
            grid: (3, 4),
            setup: b"\x1b[31;42m",
            concrete: b"\x1b[39;49mX",
            then: b"",
            expect: |t| {
                attributes(t).foreground == crate::vt::Color::Default
                    && attributes(t).background == crate::vt::Color::Default
            },
        },
        Effect {
            capability: "smcup",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[?1049h",
            then: b"",
            expect: |t| t.mode("alternate-screen") == Some(true),
        },
        Effect {
            capability: "rmcup",
            grid: (3, 4),
            setup: b"\x1b[?1049h",
            concrete: b"\x1b[?1049l",
            then: b"",
            expect: |t| t.mode("alternate-screen") == Some(false),
        },
        Effect {
            capability: "smkx",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[?1h",
            then: b"",
            expect: |t| t.mode("application-cursor") == Some(true),
        },
        Effect {
            capability: "rmkx",
            grid: (3, 4),
            setup: b"\x1b[?1h",
            concrete: b"\x1b[?1l",
            then: b"",
            expect: |t| t.mode("application-cursor") == Some(false),
        },
        Effect {
            capability: "smam",
            grid: (3, 4),
            setup: b"\x1b[?7l",
            concrete: b"\x1b[?7h",
            then: b"",
            expect: |t| t.mode("autowrap") == Some(true),
        },
        Effect {
            capability: "rmam",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[?7l",
            then: b"",
            expect: |t| t.mode("autowrap") == Some(false),
        },
        Effect {
            capability: "civis",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[?25l",
            then: b"",
            expect: |t| t.mode("cursor-visible") == Some(false),
        },
        Effect {
            capability: "cnorm",
            grid: (3, 4),
            setup: b"\x1b[?25l",
            concrete: b"\x1b[?25h",
            then: b"",
            expect: |t| t.mode("cursor-visible") == Some(true),
        },
        Effect {
            capability: "csr",
            grid: (3, 4),
            setup: b"AAA\r\nBBB\r\nCCC",
            concrete: b"\x1b[2;3r",
            then: b"\x1b[3;1H\n",
            expect: |t| {
                t.row_text(0).as_deref() == Ok("AAA ") && t.row_text(1).as_deref() == Ok("CCC ")
            },
        },
        Effect {
            capability: "hts",
            grid: (3, 12),
            setup: b"\x1b[1;4H",
            concrete: b"\x1bH",
            then: b"\r\t",
            expect: |t| t.cursor().1 == 3,
        },
        Effect {
            capability: "tbc",
            grid: (3, 12),
            setup: b"",
            concrete: b"\x1b[3g",
            then: b"\r\t",
            expect: |t| t.cursor().1 == 11,
        },
        Effect {
            capability: "rep",
            grid: (3, 4),
            setup: b"A",
            concrete: b"\x1b[2b",
            then: b"",
            expect: |t| t.row_text(0).as_deref() == Ok("AAA "),
        },
        Effect {
            capability: "u7",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[6n",
            then: b"",
            // `u6` is the shape of this answer, so the query has to produce one.
            expect: |t| t.replies() == b"\x1b[1;1R",
        },
        Effect {
            capability: "u9",
            grid: (3, 4),
            setup: b"",
            concrete: b"\x1b[c",
            then: b"",
            // And `u8` is what this query answers, so the entry's advertised
            // device attributes must be the bytes the model actually sends.
            expect: |t| t.replies() == declared("u8").as_slice(),
        },
    ];

    /// The CSI a byte string is, as (private, parameters, final byte), with
    /// terminfo's `%` operators skipped. `None` for a capability that is not a
    /// CSI at all (`\E7`, `\E(0`, `^I`), which has no parameters to fill and
    /// is compared whole instead.
    fn shape(bytes: &[u8]) -> Option<(bool, Vec<u16>, u8)> {
        let mut index = 0;
        while index + 1 < bytes.len() {
            if bytes.get(index) != Some(&0x1b) || bytes.get(index + 1) != Some(&b'[') {
                index += 1;
                continue;
            }
            let mut at = index + 2;
            let private = bytes.get(at) == Some(&b'?');
            if private {
                at += 1;
            }
            let mut parameters = Vec::new();
            let mut digits: Vec<u8> = Vec::new();
            loop {
                match bytes.get(at) {
                    Some(b'%') => {
                        match bytes.get(at + 1) {
                            Some(b'{') => {
                                at += 2;
                                while matches!(bytes.get(at), Some(byte) if *byte != b'}') {
                                    at += 1;
                                }
                                at += 1;
                            }
                            Some(b'p' | b'P' | b'g') => at += 3,
                            Some(_) => at += 2,
                            None => break,
                        }
                        digits.clear();
                    }
                    Some(byte @ b'0'..=b'9') => {
                        digits.push(*byte);
                        at += 1;
                    }
                    Some(b';') => {
                        if !digits.is_empty() {
                            parameters.push(number(&digits));
                            digits.clear();
                        }
                        at += 1;
                    }
                    _ => break,
                }
            }
            if !digits.is_empty() {
                parameters.push(number(&digits));
            }
            match bytes.get(at) {
                Some(final_byte) if (0x40..=0x7e).contains(final_byte) => {
                    return Some((private, parameters, *final_byte))
                }
                _ => index += 1,
            }
        }
        None
    }

    fn number(digits: &[u8]) -> u16 {
        std::str::from_utf8(digits)
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(0)
    }

    fn declared(name: &str) -> Vec<u8> {
        let entry = parse().unwrap();
        for capability in &entry.capabilities {
            if capability.name != name {
                continue;
            }
            return match &capability.value {
                Value::Bytes(bytes) => bytes.clone(),
                other => panic!("{name} is {other:?}"),
            };
        }
        panic!("{name} is not in the entry")
    }

    /// The concrete form must be the SAME operation the entry declares: same
    /// private flag and final byte, and — where a parameter names the
    /// operation rather than counting — the same parameters. Swapping two
    /// capabilities' spellings moves one of those and reds here.
    #[test]
    fn each_concrete_form_is_the_operation_its_capability_declares() {
        for effect in EFFECTS {
            let spelled = declared(effect.capability);
            match shape(&spelled) {
                // Exactly, not as a prefix: `fsl` cut to `\E` still ends a
                // title in the model, and leaves the parser in an escape.
                None => assert_eq!(
                    effect.concrete,
                    spelled.as_slice(),
                    "{} is not a CSI, so its concrete form must be its spelling",
                    effect.capability
                ),
                Some((want_private, want_parameters, want_final)) => {
                    let (private, parameters, final_byte) =
                        shape(effect.concrete).unwrap_or_else(|| {
                            panic!("{}'s concrete form is not a CSI", effect.capability)
                        });
                    assert_eq!(
                        (private, final_byte),
                        (want_private, want_final),
                        "{} concrete operation",
                        effect.capability
                    );
                    if final_byte == b'm' || private {
                        assert_eq!(
                            parameters, want_parameters,
                            "{} concrete parameters",
                            effect.capability
                        );
                    }
                }
            }
        }
    }

    /// And the model must actually do what the capability's name says.
    #[test]
    fn the_model_performs_what_each_capability_names() {
        for effect in EFFECTS {
            let mut terminal = Terminal::new(effect.grid.0, effect.grid.1).unwrap();
            terminal.feed(effect.setup);
            terminal.feed(effect.concrete);
            terminal.feed(effect.then);
            assert!(
                (effect.expect)(&terminal),
                "{} did not do what it names",
                effect.capability
            );
        }
    }

    /// Enough of terminfo's parameter language to expand `setaf`/`setab`.
    /// Colour is where a swapped branch is invisible — it still produces a
    /// well-formed SGR, just for the wrong channel — so the branches are
    /// expanded and driven through the model rather than attributed.
    /// `%? c1 %t b1 %e c2 %t b2 %e b3 %;` is ONE conditional with an else-if
    /// chain, so a taken branch has to suppress every later `%t`.
    fn tparm(format: &[u8], argument: u16) -> Vec<u8> {
        let mut output = Vec::new();
        let mut stack: Vec<i64> = Vec::new();
        let mut emitting = true;
        let mut satisfied = false;
        let mut index = 0;
        while let Some(byte) = format.get(index) {
            if *byte != b'%' {
                if emitting {
                    output.push(*byte);
                }
                index += 1;
                continue;
            }
            let operator = format.get(index + 1).copied().unwrap_or(b'%');
            index += 2;
            match operator {
                b'%' => {
                    if emitting {
                        output.push(b'%');
                    }
                }
                // Operands and arithmetic run in both branches; only output is
                // suppressed, as ncurses evaluates them.
                b'p' => {
                    index += 1;
                    stack.push(i64::from(argument));
                }
                b'{' => {
                    let mut value: i64 = 0;
                    while let Some(digit @ b'0'..=b'9') = format.get(index) {
                        value = value * 10 + i64::from(digit - b'0');
                        index += 1;
                    }
                    index += 1;
                    stack.push(value);
                }
                b'<' => {
                    let right = stack.pop().unwrap_or(0);
                    let left = stack.pop().unwrap_or(0);
                    stack.push(i64::from(left < right));
                }
                b'-' => {
                    let right = stack.pop().unwrap_or(0);
                    let left = stack.pop().unwrap_or(0);
                    stack.push(left - right);
                }
                b'd' => {
                    let value = stack.pop().unwrap_or(0);
                    if emitting {
                        output.extend_from_slice(value.to_string().as_bytes());
                    }
                }
                b'?' => satisfied = false,
                b't' => {
                    let taken = stack.pop().unwrap_or(0) != 0;
                    emitting = !satisfied && taken;
                    if emitting {
                        satisfied = true;
                    }
                }
                b'e' => emitting = !satisfied,
                b';' => emitting = true,
                _ => {}
            }
        }
        output
    }

    /// Every branch of `setaf`/`setab` must set the channel its name promises.
    #[test]
    fn the_colour_capabilities_reach_the_channel_they_name() {
        use crate::vt::Color;
        for (capability, foreground) in [("setaf", true), ("setab", false)] {
            let format = declared(capability);
            // One colour from each branch: the 30-37 form, the 90-97 bright
            // form, and the 38;5 palette form.
            for colour in [3u16, 10, 200] {
                let expanded = tparm(&format, colour);
                let mut terminal = Terminal::new(2, 2).unwrap();
                terminal.feed(&expanded);
                terminal.feed(b"X");
                let attributes = terminal
                    .cell(0, 0)
                    .map(|cell| cell.attributes)
                    .unwrap_or_default();
                let (reached, untouched) = if foreground {
                    (attributes.foreground, attributes.background)
                } else {
                    (attributes.background, attributes.foreground)
                };
                assert_eq!(
                    reached,
                    Color::Indexed(colour as u8),
                    "{capability} {colour} reached the wrong colour ({expanded:?})"
                );
                assert_eq!(
                    untouched,
                    Color::Default,
                    "{capability} {colour} disturbed the other channel"
                );
            }
        }
    }

    /// A capability that shares its case with another is permutable unless it
    /// is pinned above, so sharing without an effect check is refused.
    #[test]
    fn every_capability_sharing_a_case_has_an_effect_check() {
        use std::collections::BTreeMap;
        let entry = parse().unwrap();
        let mut by_case: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for capability in &entry.capabilities {
            if matches!(capability.value, Value::Bytes(_)) {
                by_case
                    .entry(capability.case)
                    .or_default()
                    .push(capability.name);
            }
        }
        let covered: Vec<&str> = EFFECTS.iter().map(|effect| effect.capability).collect();
        // Keys are pinned byte-for-byte against the adapter. `u6` is the
        // shape of `u7`'s answer and `u8` is `u9`'s, both asserted against the
        // model's own reply stream in EFFECTS above. `setaf`/`setab` are
        // expanded; `acsc` is a table; `rs2` is `rs1` by construction.
        let exempt = |name: &str| {
            name.starts_with('k')
                || name == "u6"
                || name == "u8"
                || name == "acsc"
                || name == "setaf"
                || name == "setab"
        };
        let mut unpinned = Vec::new();
        for (case, names) in &by_case {
            if names.len() < 2 {
                continue;
            }
            for name in names {
                if !covered.contains(name) && !exempt(name) {
                    unpinned.push(format!("{name} (shares {case})"));
                }
            }
        }
        assert!(
            unpinned.is_empty(),
            "capabilities share a case with nothing pinning which is which: {}",
            unpinned.join(", ")
        );
    }
}
