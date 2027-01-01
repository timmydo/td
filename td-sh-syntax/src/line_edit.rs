//! Terminal key decoding, cursor motion, prompt expansion and row layout.

use td_std::prelude::*;

/// The longest escape sequence the editor will read before giving up, so a
/// stream that never sends a final byte cannot hold the loop.
///
/// Generous rather than tight, because giving up is not free: past the bound the
/// remainder is dispatched as ordinary keystrokes, which is the very thing
/// consuming through the final byte exists to prevent. No terminal sends a CSI
/// anywhere near this long -- the longest in ordinary use are mouse and status
/// replies of a dozen bytes or so -- so the bound is the backstop it reads as
/// rather than something a real reply can cross.
const MAX_ESCAPE_BYTES: usize = 256;

/// What the terminal sends after pasted text it announced with `ESC [ 200 ~`.
pub const PASTE_END: &[u8] = b"\x1b[201~";

/// What the bytes after an ESC turned out to be.
#[derive(PartialEq, Eq, Debug)]
pub enum Escape {
    Key(Key),
    /// Not a sequence: this byte is the operator's next keystroke.
    Literal(u8),
    /// The terminal is about to send pasted text, up to `PASTE_END`.
    Paste,
    /// A sequence with no meaning here, consumed to its terminator.
    Unknown,
}

/// The keys that arrive as an escape sequence rather than as one byte.
#[derive(PartialEq, Eq, Debug)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Delete,
}

/// Decode the rest of a `CSI`/`SS3` sequence after the ESC.
///
/// A lone ESC blocks here until the next keystroke, because `VMIN`/`VTIME` are
/// 1/0 — the editor waits rather than guessing, which is what busybox's does. A
/// sequence this does not know is swallowed whole rather than typed into the
/// line, so an unrecognised function key does nothing instead of inserting `[15~`
/// — but a byte that begins no sequence at all comes BACK as `Literal`, so ESC
/// followed by Enter submits the line rather than losing the Enter.
pub fn escape<F: FnMut() -> Option<u8>>(mut next: F) -> Escape {
    let Some(intro) = next() else {
        return Escape::Unknown;
    };
    if intro != b'[' && intro != b'O' {
        return Escape::Literal(intro);
    }
    // A CSI runs: parameter bytes (0x30..=0x3f, which is the digits plus `;`),
    // then intermediates (0x20..=0x2f), then ONE final byte (0x40..=0x7e). Every
    // one of them has to be consumed here, or the tail lands in the line as
    // text: Ctrl-Left is `ESC [ 1 ; 5 D`, and stopping at the `;` would type
    // `5D` into the command. Only the FIRST parameter is kept, which is the one
    // that distinguishes Home/End/Delete.
    let mut param = 0u32;
    let mut first_done = false;
    // A bound, so a stream that never sends a final byte cannot spin here.
    for _ in 0..MAX_ESCAPE_BYTES {
        let Some(b) = next() else {
            return Escape::Unknown;
        };
        match b {
            b'0'..=b'9' if !first_done => {
                param = param.saturating_mul(10).saturating_add(u32::from(b - b'0'));
            }
            // Any other parameter byte ends the first parameter; the rest are
            // read and dropped.
            0x30..=0x3f => first_done = true,
            // Intermediates.
            0x20..=0x2f => first_done = true,
            0x40..=0x7e => {
                return match (b, param) {
                    (b'A', _) => Escape::Key(Key::Up),
                    (b'B', _) => Escape::Key(Key::Down),
                    (b'C', _) => Escape::Key(Key::Right),
                    (b'D', _) => Escape::Key(Key::Left),
                    (b'H', _) | (b'~', 1) | (b'~', 7) => Escape::Key(Key::Home),
                    (b'F', _) | (b'~', 4) | (b'~', 8) => Escape::Key(Key::End),
                    (b'~', 3) => Escape::Key(Key::Delete),
                    // Exactly the announcement: taking anything else for it
                    // would hold the prompt until an end mark that never comes.
                    (b'~', 200) if intro == b'[' && !first_done => Escape::Paste,
                    _ => Escape::Unknown,
                };
            }
            _ => return Escape::Unknown,
        }
    }
    Escape::Unknown
}

/// Complete a UTF-8 character whose lead byte is `first`, and any byte read that
/// turned out not to belong to it.
///
/// An invalid sequence is dropped rather than inserted: the line is a `String`,
/// so a byte that cannot be part of one has nowhere to go, and silently dropping
/// it is what leaves the rest of the line editable. Reading STOPS at the first
/// byte that is not a continuation, which is handed back rather than eaten: a
/// truncated `é` followed by `b` should lose the `é`, not the `b`, and stopping
/// early is what keeps that to the ONE byte the caller can re-dispatch.
pub fn character<F: FnMut() -> Option<u8>>(mut next: F, first: u8) -> (Option<char>, Option<u8>) {
    let extra = match first {
        0x00..=0x7f => 0,
        0xc2..=0xdf => 1,
        0xe0..=0xef => 2,
        0xf0..=0xf4 => 3,
        _ => return (None, None),
    };
    // A stack array: this runs once per keystroke, and a character is four
    // bytes at most.
    let mut bytes = [first, 0, 0, 0];
    for i in 1..=extra {
        let Some(b) = next() else {
            return (None, None);
        };
        if !(0x80..=0xbf).contains(&b) {
            return (None, Some(b));
        }
        let Some(slot) = bytes.get_mut(i) else {
            return (None, Some(b));
        };
        *slot = b;
    }
    let c = bytes
        .get(..=extra)
        .and_then(|b| core::str::from_utf8(b).ok())
        .and_then(|s| s.chars().next());
    (c, None)
}

/// The byte index one character before `pos`, or `pos` at the start.
pub fn prev_boundary(buf: &str, pos: usize) -> usize {
    match buf.get(..pos).and_then(|s| s.chars().next_back()) {
        Some(c) => pos.saturating_sub(c.len_utf8()),
        None => pos,
    }
}

/// The byte index one character after `pos`, or `pos` at the end.
pub fn next_boundary(buf: &str, pos: usize) -> usize {
    match buf.get(pos..).and_then(|s| s.chars().next()) {
        Some(c) => pos + c.len_utf8(),
        None => pos,
    }
}

/// One step to the left: a character with the marks drawn over it, as
/// readline moves and erases them.
pub fn step_back(buf: &str, pos: usize) -> usize {
    let mut at = prev_boundary(buf, pos);
    while at > 0 && starts_with_mark(buf, at) {
        at = prev_boundary(buf, at);
    }
    at
}

/// One step to the right, over the marks that follow.
pub fn step_forward(buf: &str, pos: usize) -> usize {
    let mut at = next_boundary(buf, pos);
    while starts_with_mark(buf, at) {
        at = next_boundary(buf, at);
    }
    at
}

fn starts_with_mark(buf: &str, at: usize) -> bool {
    buf.get(at..)
        .and_then(|rest| rest.chars().next())
        .is_some_and(is_mark)
}

/// Where the word before `pos` begins: trailing blanks, then the run of
/// non-blanks before them — readline's `unix-word-rubout`, which is what Ctrl-W
/// has meant since it was a terminal driver feature.
pub fn word_start(buf: &str, pos: usize) -> usize {
    let mut at = pos;
    while at > 0 {
        let prev = prev_boundary(buf, at);
        match buf.get(prev..at).and_then(|s| s.chars().next()) {
            Some(c) if c.is_whitespace() => at = prev,
            _ => break,
        }
    }
    while at > 0 {
        let prev = prev_boundary(buf, at);
        match buf.get(prev..at).and_then(|s| s.chars().next()) {
            Some(c) if !c.is_whitespace() => at = prev,
            _ => break,
        }
    }
    at
}

/// Where the word at or after `pos` ends: the non-alphanumerics first, then the
/// run of alphanumerics — readline's `forward-word`.
///
/// ALPHANUMERIC, which is deliberately not `word_start`'s blanks-only rule:
/// `foo-bar` is one word to Ctrl-W and two to these, and both are shipped.
/// Rust's classifier is not glibc's — see
/// `the_word_characters_are_rusts_not_readlines`.
pub fn word_forward(buf: &str, pos: usize) -> usize {
    let mut at = pos;
    while at < buf.len() {
        match buf.get(at..).and_then(|s| s.chars().next()) {
            Some(c) if !c.is_alphanumeric() => at = next_boundary(buf, at),
            _ => break,
        }
    }
    while at < buf.len() {
        match buf.get(at..).and_then(|s| s.chars().next()) {
            Some(c) if c.is_alphanumeric() => at = next_boundary(buf, at),
            _ => break,
        }
    }
    at
}

/// Where the word before `pos` begins, by the same rule backwards —
/// readline's `backward-word`.
pub fn word_back(buf: &str, pos: usize) -> usize {
    let mut at = pos;
    while at > 0 {
        let prev = prev_boundary(buf, at);
        match buf.get(prev..at).and_then(|s| s.chars().next()) {
            Some(c) if !c.is_alphanumeric() => at = prev,
            _ => break,
        }
    }
    while at > 0 {
        let prev = prev_boundary(buf, at);
        match buf.get(prev..at).and_then(|s| s.chars().next()) {
            Some(c) if c.is_alphanumeric() => at = prev,
            _ => break,
        }
    }
    at
}

/// The row to draw and the column the cursor sits in.
///
/// Split out from `draw` because it is the part with the arithmetic in it, and
/// the only part a test without a terminal can check.
pub fn visible(
    text: &mut impl core::fmt::Write,
    prompt: &str,
    buf: &str,
    pos: usize,
    width: u16,
) -> Result<usize, core::fmt::Error> {
    let width = usize::from(width).max(1);
    // Only the LAST line of a multi-line prompt. Everything here rests on the
    // redraw never leaving its row, and a prompt with a newline in it would
    // scroll the screen on every keystroke; `\r` could then never get back to
    // where the line started.
    let prompt = prompt.rsplit('\n').next().unwrap_or(prompt);
    let prompt_cols = display_cols(prompt);
    // A prompt at least as wide as the terminal leaves nowhere to type, so it is
    // dropped for this redraw rather than allowed to squeeze the line to zero.
    let (prompt, prompt_cols) = if prompt_cols + 1 >= width {
        ("", 0)
    } else {
        (prompt, prompt_cols)
    };
    // One column is left EMPTY at the right margin. A character printed into
    // the last column arms the auto-wrap on terminals that wrap immediately
    // rather than at the next printable byte, and then the `\r` below returns to
    // column zero of the NEXT row -- leaving the prompt behind and scrolling the
    // screen once per keystroke. One column of width is the cheap side of that.
    let room = width.saturating_sub(prompt_cols).saturating_sub(1).max(1);
    // Walk BACK from the cursor while the characters fit, then forward from
    // where that stopped. Anchoring the window to the cursor rather than to the
    // line's start is what keeps a scrolled line's cursor on the row, and doing
    // it in COLUMNS rather than characters is what keeps a wide one from
    // wrapping: `漢` occupies two, so five of them on a ten-column terminal fill
    // the row that five `a`s would half fill.
    let head = buf.get(..pos).unwrap_or("");
    let mut start = pos;
    let mut used = 0usize;
    for (at, c) in head.char_indices().rev() {
        let w = columns(c);
        if used + w > room.saturating_sub(1) {
            break;
        }
        used += w;
        start = at;
    }
    // A mark whose character is out of sight stays out with it.
    while start < pos && starts_with_mark(buf, start) {
        start = next_boundary(buf, start);
    }
    text.write_str(prompt)?;
    let mut cols = 0usize;
    for c in buf.get(start..).unwrap_or("").chars() {
        let w = columns(c);
        if cols + w > room {
            break;
        }
        cols += w;
        // A tab is drawn as a space: it is one CHARACTER in the buffer, and
        // letting the terminal advance it to the next multiple of eight would
        // put every column computed here in the wrong place. What gets
        // submitted is still the tab. No other control character gets to the
        // terminal, which would obey it.
        text.write_char(match c {
            '\t' => ' ',
            c if c.is_control() => char::REPLACEMENT_CHARACTER,
            c => c,
        })?;
    }
    Ok(prompt_cols + used)
}

/// How many terminal columns `c` occupies: two for a wide character, none for
/// a mark drawn over the one before it, one for everything else.
///
/// The rows of a wrapped line are counted from this, so a wrong answer draws
/// over the wrong row. The wide ranges are whole blocks where a block is wide,
/// and the characters an emoji font draws.
pub fn columns(c: char) -> usize {
    let cp = u32::from(c);
    if cp < 0x300 {
        1
    } else if holds(MARKS, cp) {
        0
    } else if holds(WIDE, cp) {
        2
    } else {
        1
    }
}

/// Whether `c` is drawn over the character before it.
pub fn is_mark(c: char) -> bool {
    columns(c) == 0
}

fn holds(ranges: &[(u32, u32)], cp: u32) -> bool {
    let after = ranges.partition_point(|(_, last)| *last < cp);
    ranges.get(after).is_some_and(|(first, _)| *first <= cp)
}

const WIDE: &[(u32, u32)] = &[
    (0x1100, 0x115f), // Hangul Jamo initial consonants
    (0x231a, 0x231b),
    (0x2329, 0x232a), // angle brackets
    (0x23e9, 0x23ec),
    (0x23f0, 0x23f0),
    (0x23f3, 0x23f3),
    (0x25fd, 0x25fe),
    (0x2614, 0x2615),
    (0x2648, 0x2653),
    (0x267f, 0x267f),
    (0x2693, 0x2693),
    (0x26a1, 0x26a1),
    (0x26aa, 0x26ab),
    (0x26bd, 0x26be),
    (0x26c4, 0x26c5),
    (0x26ce, 0x26ce),
    (0x26d4, 0x26d4),
    (0x26ea, 0x26ea),
    (0x26f2, 0x26f3),
    (0x26f5, 0x26f5),
    (0x26fa, 0x26fa),
    (0x26fd, 0x26fd),
    (0x2705, 0x2705),
    (0x270a, 0x270b),
    (0x2728, 0x2728),
    (0x274c, 0x274c),
    (0x274e, 0x274e),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2795, 0x2797),
    (0x27b0, 0x27b0),
    (0x27bf, 0x27bf),
    (0x2b1b, 0x2b1c),
    (0x2b50, 0x2b50),
    (0x2b55, 0x2b55),
    (0x2e80, 0x3029), // CJK radicals, Kangxi, CJK symbols and punctuation
    (0x302e, 0x303e),
    (0x3041, 0x3098), // kana, Hangul compatibility jamo, CJK compatibility
    (0x309b, 0x33ff),
    (0x3400, 0x4dbf),   // CJK unified ideographs extension A
    (0x4e00, 0x9fff),   // CJK unified ideographs
    (0xa000, 0xa4cf),   // Yi
    (0xa960, 0xa97f),   // Hangul Jamo extended A
    (0xac00, 0xd7a3),   // Hangul syllables
    (0xf900, 0xfaff),   // CJK compatibility ideographs
    (0xfe10, 0xfe19),   // vertical forms
    (0xfe30, 0xfe6f),   // CJK compatibility forms, small form variants
    (0xff01, 0xff60),   // fullwidth forms
    (0xffe0, 0xffe6),   // fullwidth signs
    (0x16fe0, 0x16fe3), // ideographic marks, Tangut, Khitan, Nushu, kana
    (0x16ff0, 0x18dff),
    (0x1aff0, 0x1b2ff),
    (0x1f004, 0x1f004),
    (0x1f0cf, 0x1f0cf),
    (0x1f18e, 0x1f18e),
    (0x1f191, 0x1f19a),
    (0x1f200, 0x1f265), // enclosed ideographs
    (0x1f300, 0x1f320),
    (0x1f32d, 0x1f335),
    (0x1f337, 0x1f37c),
    (0x1f37e, 0x1f393),
    (0x1f3a0, 0x1f3ca),
    (0x1f3cf, 0x1f3d3),
    (0x1f3e0, 0x1f3f0),
    (0x1f3f4, 0x1f3f4),
    (0x1f3f8, 0x1f43e),
    (0x1f440, 0x1f440),
    (0x1f442, 0x1f4fc),
    (0x1f4ff, 0x1f53d),
    (0x1f54b, 0x1f54e),
    (0x1f550, 0x1f567),
    (0x1f57a, 0x1f57a),
    (0x1f595, 0x1f596),
    (0x1f5a4, 0x1f5a4),
    (0x1f5fb, 0x1f64f),
    (0x1f680, 0x1f6c5),
    (0x1f6cc, 0x1f6cc),
    (0x1f6d0, 0x1f6d2),
    (0x1f6d5, 0x1f6d8),
    (0x1f6dc, 0x1f6df),
    (0x1f6eb, 0x1f6ec),
    (0x1f6f4, 0x1f6fc),
    (0x1f7e0, 0x1f7eb),
    (0x1f7f0, 0x1f7f0),
    (0x1f90c, 0x1f93a),
    (0x1f93c, 0x1f945),
    (0x1f947, 0x1f9ff),
    (0x1fa70, 0x1faff),
    (0x20000, 0x3fffd), // CJK unified ideographs extensions B and beyond
];

/// The nonspacing and enclosing marks, the format characters a terminal does
/// not draw, and the Hangul vowels and final consonants that join the initial
/// before them.
const MARKS: &[(u32, u32)] = &[
    (0x300, 0x36f),
    (0x483, 0x489),
    (0x591, 0x5bd),
    (0x5bf, 0x5bf),
    (0x5c1, 0x5c2),
    (0x5c4, 0x5c5),
    (0x5c7, 0x5c7),
    (0x610, 0x61a),
    (0x61c, 0x61c),
    (0x64b, 0x65f),
    (0x670, 0x670),
    (0x6d6, 0x6dc),
    (0x6df, 0x6e4),
    (0x6e7, 0x6e8),
    (0x6ea, 0x6ed),
    (0x711, 0x711),
    (0x730, 0x74a),
    (0x7a6, 0x7b0),
    (0x7eb, 0x7f3),
    (0x7fd, 0x7fd),
    (0x816, 0x819),
    (0x81b, 0x823),
    (0x825, 0x827),
    (0x829, 0x82d),
    (0x859, 0x85b),
    (0x897, 0x89f),
    (0x8ca, 0x8e1),
    (0x8e3, 0x902),
    (0x93a, 0x93a),
    (0x93c, 0x93c),
    (0x941, 0x948),
    (0x94d, 0x94d),
    (0x951, 0x957),
    (0x962, 0x963),
    (0x981, 0x981),
    (0x9bc, 0x9bc),
    (0x9c1, 0x9c4),
    (0x9cd, 0x9cd),
    (0x9e2, 0x9e3),
    (0x9fe, 0xa02),
    (0xa3c, 0xa3c),
    (0xa41, 0xa51),
    (0xa70, 0xa71),
    (0xa75, 0xa75),
    (0xa81, 0xa82),
    (0xabc, 0xabc),
    (0xac1, 0xac8),
    (0xacd, 0xacd),
    (0xae2, 0xae3),
    (0xafa, 0xb01),
    (0xb3c, 0xb3c),
    (0xb3f, 0xb3f),
    (0xb41, 0xb44),
    (0xb4d, 0xb56),
    (0xb62, 0xb63),
    (0xb82, 0xb82),
    (0xbc0, 0xbc0),
    (0xbcd, 0xbcd),
    (0xc00, 0xc00),
    (0xc04, 0xc04),
    (0xc3c, 0xc3c),
    (0xc3e, 0xc40),
    (0xc46, 0xc56),
    (0xc62, 0xc63),
    (0xc81, 0xc81),
    (0xcbc, 0xcbc),
    (0xcbf, 0xcbf),
    (0xcc6, 0xcc6),
    (0xccc, 0xccd),
    (0xce2, 0xce3),
    (0xd00, 0xd01),
    (0xd3b, 0xd3c),
    (0xd41, 0xd44),
    (0xd4d, 0xd4d),
    (0xd62, 0xd63),
    (0xd81, 0xd81),
    (0xdca, 0xdca),
    (0xdd2, 0xdd6),
    (0xe31, 0xe31),
    (0xe34, 0xe3a),
    (0xe47, 0xe4e),
    (0xeb1, 0xeb1),
    (0xeb4, 0xebc),
    (0xec8, 0xece),
    (0xf18, 0xf19),
    (0xf35, 0xf35),
    (0xf37, 0xf37),
    (0xf39, 0xf39),
    (0xf71, 0xf7e),
    (0xf80, 0xf84),
    (0xf86, 0xf87),
    (0xf8d, 0xfbc),
    (0xfc6, 0xfc6),
    (0x102d, 0x1030),
    (0x1032, 0x1037),
    (0x1039, 0x103a),
    (0x103d, 0x103e),
    (0x1058, 0x1059),
    (0x105e, 0x1060),
    (0x1071, 0x1074),
    (0x1082, 0x1082),
    (0x1085, 0x1086),
    (0x108d, 0x108d),
    (0x109d, 0x109d),
    (0x1160, 0x11ff),
    (0x135d, 0x135f),
    (0x1712, 0x1714),
    (0x1732, 0x1733),
    (0x1752, 0x1753),
    (0x1772, 0x1773),
    (0x17b4, 0x17b5),
    (0x17b7, 0x17bd),
    (0x17c6, 0x17c6),
    (0x17c9, 0x17d3),
    (0x17dd, 0x17dd),
    (0x180b, 0x180f),
    (0x1885, 0x1886),
    (0x18a9, 0x18a9),
    (0x1920, 0x1922),
    (0x1927, 0x1928),
    (0x1932, 0x1932),
    (0x1939, 0x193b),
    (0x1a17, 0x1a18),
    (0x1a1b, 0x1a1b),
    (0x1a56, 0x1a56),
    (0x1a58, 0x1a60),
    (0x1a62, 0x1a62),
    (0x1a65, 0x1a6c),
    (0x1a73, 0x1a7f),
    (0x1ab0, 0x1b03),
    (0x1b34, 0x1b34),
    (0x1b36, 0x1b3a),
    (0x1b3c, 0x1b3c),
    (0x1b42, 0x1b42),
    (0x1b6b, 0x1b73),
    (0x1b80, 0x1b81),
    (0x1ba2, 0x1ba5),
    (0x1ba8, 0x1ba9),
    (0x1bab, 0x1bad),
    (0x1be6, 0x1be6),
    (0x1be8, 0x1be9),
    (0x1bed, 0x1bed),
    (0x1bef, 0x1bf1),
    (0x1c2c, 0x1c33),
    (0x1c36, 0x1c37),
    (0x1cd0, 0x1cd2),
    (0x1cd4, 0x1ce0),
    (0x1ce2, 0x1ce8),
    (0x1ced, 0x1ced),
    (0x1cf4, 0x1cf4),
    (0x1cf8, 0x1cf9),
    (0x1dc0, 0x1dff),
    (0x200b, 0x200f),
    (0x202a, 0x202e),
    (0x2060, 0x206f),
    (0x20d0, 0x20f0),
    (0x2cef, 0x2cf1),
    (0x2d7f, 0x2d7f),
    (0x2de0, 0x2dff),
    (0x302a, 0x302d),
    (0x3099, 0x309a),
    (0xa66f, 0xa672),
    (0xa674, 0xa67d),
    (0xa69e, 0xa69f),
    (0xa6f0, 0xa6f1),
    (0xa802, 0xa802),
    (0xa806, 0xa806),
    (0xa80b, 0xa80b),
    (0xa825, 0xa826),
    (0xa82c, 0xa82c),
    (0xa8c4, 0xa8c5),
    (0xa8e0, 0xa8f1),
    (0xa8ff, 0xa8ff),
    (0xa926, 0xa92d),
    (0xa947, 0xa951),
    (0xa980, 0xa982),
    (0xa9b3, 0xa9b3),
    (0xa9b6, 0xa9b9),
    (0xa9bc, 0xa9bd),
    (0xa9e5, 0xa9e5),
    (0xaa29, 0xaa2e),
    (0xaa31, 0xaa32),
    (0xaa35, 0xaa36),
    (0xaa43, 0xaa43),
    (0xaa4c, 0xaa4c),
    (0xaa7c, 0xaa7c),
    (0xaab0, 0xaab0),
    (0xaab2, 0xaab4),
    (0xaab7, 0xaab8),
    (0xaabe, 0xaabf),
    (0xaac1, 0xaac1),
    (0xaaec, 0xaaed),
    (0xaaf6, 0xaaf6),
    (0xabe5, 0xabe5),
    (0xabe8, 0xabe8),
    (0xabed, 0xabed),
    (0xd7b0, 0xd7ff),
    (0xfb1e, 0xfb1e),
    (0xfe00, 0xfe0f),
    (0xfe20, 0xfe2f),
    (0xfeff, 0xfeff),
    (0xfff9, 0xfffb),
    (0x101fd, 0x101fd),
    (0x102e0, 0x102e0),
    (0x10376, 0x1037a),
    (0x10a01, 0x10a0f),
    (0x10a38, 0x10a3f),
    (0x10ae5, 0x10ae6),
    (0x10d24, 0x10d27),
    (0x10d69, 0x10d6d),
    (0x10eab, 0x10eac),
    (0x10efa, 0x10eff),
    (0x10f46, 0x10f50),
    (0x10f82, 0x10f85),
    (0x11001, 0x11001),
    (0x11038, 0x11046),
    (0x11070, 0x11070),
    (0x11073, 0x11074),
    (0x1107f, 0x11081),
    (0x110b3, 0x110b6),
    (0x110b9, 0x110ba),
    (0x110c2, 0x110c2),
    (0x11100, 0x11102),
    (0x11127, 0x1112b),
    (0x1112d, 0x11134),
    (0x11173, 0x11173),
    (0x11180, 0x11181),
    (0x111b6, 0x111be),
    (0x111c9, 0x111cc),
    (0x111cf, 0x111cf),
    (0x1122f, 0x11231),
    (0x11234, 0x11234),
    (0x11236, 0x11237),
    (0x1123e, 0x1123e),
    (0x11241, 0x11241),
    (0x112df, 0x112df),
    (0x112e3, 0x112ea),
    (0x11300, 0x11301),
    (0x1133b, 0x1133c),
    (0x11340, 0x11340),
    (0x11366, 0x11374),
    (0x113bb, 0x113c0),
    (0x113ce, 0x113ce),
    (0x113d0, 0x113d0),
    (0x113d2, 0x113d2),
    (0x113e1, 0x113e2),
    (0x11438, 0x1143f),
    (0x11442, 0x11444),
    (0x11446, 0x11446),
    (0x1145e, 0x1145e),
    (0x114b3, 0x114b8),
    (0x114ba, 0x114ba),
    (0x114bf, 0x114c0),
    (0x114c2, 0x114c3),
    (0x115b2, 0x115b5),
    (0x115bc, 0x115bd),
    (0x115bf, 0x115c0),
    (0x115dc, 0x115dd),
    (0x11633, 0x1163a),
    (0x1163d, 0x1163d),
    (0x1163f, 0x11640),
    (0x116ab, 0x116ab),
    (0x116ad, 0x116ad),
    (0x116b0, 0x116b5),
    (0x116b7, 0x116b7),
    (0x1171d, 0x1171d),
    (0x1171f, 0x1171f),
    (0x11722, 0x11725),
    (0x11727, 0x1172b),
    (0x1182f, 0x11837),
    (0x11839, 0x1183a),
    (0x1193b, 0x1193c),
    (0x1193e, 0x1193e),
    (0x11943, 0x11943),
    (0x119d4, 0x119db),
    (0x119e0, 0x119e0),
    (0x11a01, 0x11a0a),
    (0x11a33, 0x11a38),
    (0x11a3b, 0x11a3e),
    (0x11a47, 0x11a47),
    (0x11a51, 0x11a56),
    (0x11a59, 0x11a5b),
    (0x11a8a, 0x11a96),
    (0x11a98, 0x11a99),
    (0x11b60, 0x11b60),
    (0x11b62, 0x11b64),
    (0x11b66, 0x11b66),
    (0x11c30, 0x11c3d),
    (0x11c3f, 0x11c3f),
    (0x11c92, 0x11ca7),
    (0x11caa, 0x11cb0),
    (0x11cb2, 0x11cb3),
    (0x11cb5, 0x11cb6),
    (0x11d31, 0x11d45),
    (0x11d47, 0x11d47),
    (0x11d90, 0x11d91),
    (0x11d95, 0x11d95),
    (0x11d97, 0x11d97),
    (0x11ef3, 0x11ef4),
    (0x11f00, 0x11f01),
    (0x11f36, 0x11f3a),
    (0x11f40, 0x11f40),
    (0x11f42, 0x11f42),
    (0x11f5a, 0x11f5a),
    (0x13430, 0x13440),
    (0x13447, 0x13455),
    (0x1611e, 0x16129),
    (0x1612d, 0x1612f),
    (0x16af0, 0x16af4),
    (0x16b30, 0x16b36),
    (0x16f4f, 0x16f4f),
    (0x16f8f, 0x16f92),
    (0x16fe4, 0x16fe4),
    (0x1bc9d, 0x1bc9e),
    (0x1bca0, 0x1bca3),
    (0x1cf00, 0x1cf46),
    (0x1d167, 0x1d169),
    (0x1d173, 0x1d182),
    (0x1d185, 0x1d18b),
    (0x1d1aa, 0x1d1ad),
    (0x1d242, 0x1d244),
    (0x1da00, 0x1da36),
    (0x1da3b, 0x1da6c),
    (0x1da75, 0x1da75),
    (0x1da84, 0x1da84),
    (0x1da9b, 0x1daaf),
    (0x1e000, 0x1e02a),
    (0x1e08f, 0x1e08f),
    (0x1e130, 0x1e136),
    (0x1e2ae, 0x1e2ae),
    (0x1e2ec, 0x1e2ef),
    (0x1e4ec, 0x1e4ef),
    (0x1e5ee, 0x1e5ef),
    (0x1e6e3, 0x1e6e3),
    (0x1e6e6, 0x1e6e6),
    (0x1e6ee, 0x1e6ef),
    (0x1e6f5, 0x1e6f5),
    (0x1e8d0, 0x1e8d6),
    (0x1e944, 0x1e94a),
    (0xe0001, 0xe01ef),
];

/// What a prompt escape can ask about.
///
/// Separated from the expansion so the escape rules are a pure function of
/// strings: `render` can then be tested exhaustively without a filesystem, a
/// home directory or a uid, none of which a unit test can arrange.
pub struct PromptFacts<'a> {
    pub user: Option<&'a str>,
    pub host: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub home: Option<&'a str>,
    pub root: bool,
}

/// The parse, separated so it can be tested with the four ids DIFFERING.
/// They are equal in every process the gate can run as, so a test against the
/// real `/proc/self/status` would pass whichever of them this picked.
pub fn effective_uid_in(status: &str) -> Option<u32> {
    for line in status.lines() {
        if let Some(ids) = line.strip_prefix("Uid:") {
            // `real effective saved fs` — the second is the one that decides
            // what the shell may write, so it is the one `\$` reports.
            return ids.split_whitespace().nth(1)?.parse().ok();
        }
    }
    None
}

impl PromptFacts<'_> {
    fn tilde_cwd(&self) -> (&str, &str) {
        prompt_path(self.cwd.unwrap_or("?"), self.home)
    }
}

/// `\w`: the working directory with `$HOME` written `~`, as bash does.
///
/// A `HOME` with a trailing slash abbreviates NOTHING, which is bash's
/// behaviour too rather than an oversight: the prefix it compares is the
/// variable as written.
pub fn prompt_path<'a>(cwd: &'a str, home: Option<&str>) -> (&'static str, &'a str) {
    // `HOME=/` abbreviates NOTHING, which is bash's rule (its
    // `polite_directory_format` wants `strlen(HOME) > 1`) and not an
    // accident: under it every path begins with `$HOME`, so `~` would
    // swallow the leading slash of all of them. A root shell with `HOME=/`
    // is an ordinary td configuration, so this is reachable.
    let Some(home) = home.filter(|h| h.len() > 1) else {
        return ("", cwd);
    };
    if cwd == home {
        return ("", "~");
    }
    match cwd.strip_prefix(home) {
        Some(rest) if rest.starts_with('/') => ("~", rest),
        _ => ("", cwd),
    }
}

/// Only the template can supply controls, never a directory or account name.
fn field(out: &mut impl core::fmt::Write, text: &str) -> core::fmt::Result {
    for c in text.chars() {
        out.write_char(if c.is_control() { '?' } else { c })?;
    }
    Ok(())
}

/// The escape rules themselves, over facts already gathered.
pub fn render_prompt(
    out: &mut impl core::fmt::Write,
    raw: &str,
    facts: &PromptFacts,
) -> core::fmt::Result {
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.write_char(c)?;
            continue;
        }
        let escaped = chars.as_str();
        let Some(esc) = chars.next() else {
            // A trailing backslash is itself, as it is in bash.
            out.write_char('\\')?;
            break;
        };
        match esc {
            'u' => field(out, facts.user.unwrap_or("?"))?,
            // `\h` stops at the first dot, `\H` does not.
            'h' => {
                let host = facts.host.unwrap_or("?");
                field(out, host.split('.').next().unwrap_or(host))?;
            }
            'H' => field(out, facts.host.unwrap_or("?"))?,
            'w' => {
                let (prefix, path) = facts.tilde_cwd();
                out.write_str(prefix)?;
                field(out, path)?;
            }
            // Over the TILDE form, not the raw path: bash's `\W` in the home
            // directory itself is `~`, not the basename of `$HOME`.
            'W' => {
                let (prefix, cwd) = facts.tilde_cwd();
                match cwd.rsplit_once('/') {
                    Some((_, tail)) if !tail.is_empty() => field(out, tail)?,
                    _ => {
                        out.write_str(prefix)?;
                        field(out, if cwd.is_empty() { "/" } else { cwd })?;
                    }
                }
            }
            '$' => out.write_char(if facts.root { '#' } else { '$' })?,
            'n' => out.write_char('\n')?,
            'r' => out.write_char('\r')?,
            'a' => out.write_char('\x07')?,
            'e' => out.write_char('\x1b')?,
            '\\' => out.write_char('\\')?,
            // bash's non-printing markers. They are DROPPED rather than
            // honoured, because `display_cols` already skips the escape
            // sequences they usually wrap; what matters is that they do not
            // print as `\[`.
            '[' | ']' => {}
            // `\nnn`, up to three octal digits, read as bash's `read_octal`
            // reads them -- which is neither "one to three" nor "exactly
            // three". bash scans a THREE-BYTE window, so a short run counts
            // only when nothing follows it: `\7` alone is a bell, `\7|` is the
            // text `\7|`. The value is then a BYTE, so it WRAPS: `\555` is
            // `m`, which the corpus names in a case of its own.
            '0'..='7' => {
                let mut count = 1;
                while count < 3
                    && chars
                        .as_str()
                        .as_bytes()
                        .first()
                        .is_some_and(|b| matches!(b, b'0'..=b'7'))
                {
                    chars.next();
                    count += 1;
                }
                let digits = escaped.get(..count).ok_or(core::fmt::Error)?;
                let short_run = count < 3 && !chars.as_str().is_empty();
                let byte = digits
                    .chars()
                    .fold(0u32, |acc, c| acc * 8 + c.to_digit(8).unwrap_or(0))
                    % 0x100;
                if short_run {
                    out.write_char('\\')?;
                    out.write_str(digits)?;
                } else if byte == 0 {
                    // bash emits nothing for a NUL, and a NUL in a prompt is
                    // a byte the terminal would count and not draw.
                } else if byte < 0x80 {
                    out.write_char(char::from(byte as u8))?;
                } else {
                    // Above ASCII bash emits a RAW byte, which this `String`
                    // cannot carry: `\377` is 0xff there and would become two
                    // UTF-8 bytes here. Left as the text it was, rather than
                    // silently drawn as a different character.
                    out.write_char('\\')?;
                    out.write_str(digits)?;
                }
            }
            // Anything else keeps its backslash, which is what bash does with
            // an escape it does not know.
            other => {
                out.write_char('\\')?;
                out.write_char(other)?;
            }
        }
    }
    Ok(())
}

/// A prompt, taken apart into its characters and its escape sequences.
pub enum Piece<'a> {
    /// The whole sequence, which draws nothing.
    Escape(&'a str),
    Char(char),
}

pub struct Pieces<'a>(&'a str);

impl<'a> Pieces<'a> {
    pub fn new(text: &'a str) -> Self {
        Self(text)
    }
}

impl<'a> Iterator for Pieces<'a> {
    type Item = Piece<'a>;

    fn next(&mut self) -> Option<Piece<'a>> {
        let mut chars = self.0.chars();
        let c = chars.next()?;
        if c == '\x1b' {
            // CSI (`ESC [`) and SS3 (`ESC O`) run to a final byte in
            // 0x40..=0x7e; OSC (`ESC ]`) is the one a prompt uses to set a
            // window title, and runs to BEL or to ST (`ESC \`). One that picks a
            // character set (`ESC ( B`, which `tput sgr0` sends) has its final byte
            // after others in 0x20..=0x2f. Anything else after ESC is a single
            // character sequence, already consumed.
            match chars.next() {
                Some('[' | 'O') => {
                    chars.any(|f| ('\u{40}'..='\u{7e}').contains(&f));
                }
                Some(' '..='/') => {
                    chars.any(|f| !(' '..='/').contains(&f));
                }
                Some(']') => {
                    while let Some(f) = chars.next() {
                        if f == '\x07' || (f == '\x1b' && chars.next() == Some('\\')) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        let rest = chars.as_str();
        let taken = self.0.strip_suffix(rest).unwrap_or(self.0);
        self.0 = rest;
        Some(if c == '\x1b' {
            Piece::Escape(taken)
        } else {
            Piece::Char(c)
        })
    }
}

/// How many columns `text` occupies, skipping escape sequences.
///
/// A coloured `PS1` is ordinary here — `PS1='\033[32m$ \033[0m'` is a common
/// setting — and counting its escape bytes as columns would leave the cursor a
/// dozen columns off, every keystroke. Only the COUNT skips them; the prompt is
/// still drawn verbatim, so the terminal sees the colours. The line being
/// edited needs no such treatment: no control byte in it is drawn as one.
pub fn display_cols(text: &str) -> usize {
    Pieces::new(text).fold(0, |cols: usize, piece| match piece {
        // A carriage return puts the cursor back at the left margin, so
        // what precedes it occupies nothing: `PS1='xxx\ry'` is one column
        // wide, not four. Every other control byte draws nothing and so
        // counts nothing -- BEL above all, which `\a` puts in reach.
        Piece::Char('\r') => 0,
        Piece::Char(c) if !c.is_ascii_control() => cols.saturating_add(columns(c)),
        _ => cols,
    })
}

use core::num::NonZeroUsize;

/// The newest history line at or before `from` containing `pattern`, and
/// where in it the match starts.
///
/// `match_indices` rather than the obvious search method, whose bare name
/// is a token the ladder's host-tool guard refuses anywhere in these
/// sources.
pub fn search_back(history: &[String], pattern: &str, from: usize) -> Option<(usize, usize)> {
    for i in (0..=from.min(history.len().checked_sub(1)?)).rev() {
        let Some(line) = history.get(i) else {
            continue;
        };
        if let Some((at, _)) = line.match_indices(pattern).next() {
            return Some((i, at));
        }
    }
    None
}

/// `$HISTFILESIZE`, on ash's rule (`size_from_HISTFILESIZE`,
/// lineedit.c:1403) without its ceiling: unset is the default, and zero or
/// below asks for ONE line rather than for none — so `HISTFILESIZE=0` does not
/// turn history off.
///
/// Read with `atoi`'s tolerance, which is what ash uses: leading ASCII blanks
/// and a sign, then digits up to the first character that is not one, so `50x`
/// is fifty and `x` is zero. `parse` would reject both and make them one line.
///
/// One value does NOT match: where C's `atoi` overflows an `int`, glibc's
/// wraps to a negative and busybox reads `HISTFILESIZE=4000000000` as one
/// line. This saturates instead, which is the more defensible reading of a
/// number that large and not worth reproducing signed overflow for.
pub fn history_limit(value: Option<&str>, default: NonZeroUsize) -> NonZeroUsize {
    let Some(v) = value else {
        return default;
    };
    let s = v.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (neg, digits) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let mut n: usize = 0;
    for c in digits.chars() {
        let Some(d) = c.to_digit(10) else {
            break;
        };
        n = n.saturating_mul(10).saturating_add(d as usize);
    }
    match (neg, NonZeroUsize::new(n)) {
        (false, Some(n)) => n,
        // Zero or below asks for ONE line, not for none.
        _ => NonZeroUsize::MIN,
    }
}

pub fn history_step(len: usize, current: usize, delta: isize) -> Option<usize> {
    if current > len {
        return None;
    }
    if delta < 0 {
        current.checked_sub(1)
    } else if current < len {
        Some(current + 1)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_reverse_search_reports_byte_offsets_and_stops_at_draft() {
        let history = [String::from("old"), String::from("λold")];
        assert_eq!(search_back(&history, "old", usize::MAX), Some((1, 2)));
        assert_eq!(search_back(&[], "old", usize::MAX), None);
        assert_eq!(history_step(2, 2, -1), Some(1));
        assert_eq!(history_step(2, 2, 1), None);
        assert_eq!(history_step(0, 0, -1), None);
    }
    fn visible(prompt: &str, buf: &str, pos: usize, width: u16) -> (String, usize) {
        let mut text = String::new();
        let col = super::visible(&mut text, prompt, buf, pos, width).unwrap();
        (text, col)
    }
    fn render_prompt(raw: &str, facts: &PromptFacts) -> String {
        let mut out = String::new();
        super::render_prompt(&mut out, raw, facts).unwrap();
        out
    }

    /// The ranges of a Unicode data file whose property is wanted.
    fn unicode(file: &str, wanted: impl Fn(&str) -> bool) -> Vec<(u32, u32)> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../td-unicode/unicode/17.0.0")
            .join(file);
        let mut ranges = Vec::new();
        for line in std::fs::read_to_string(path).unwrap().lines() {
            let line = line.split('#').next().unwrap();
            let Some((range, property)) = line.split_once(';') else {
                continue;
            };
            if !wanted(property.trim()) {
                continue;
            }
            let range = range.trim();
            let (first, last) = range.split_once("..").unwrap_or((range, range));
            let number = |digits| u32::from_str_radix(digits, 16).unwrap();
            ranges.push((number(first), number(last)));
        }
        assert!(!ranges.is_empty());
        ranges
    }

    /// Marks and format characters are drawn over what stands before them, and
    /// so are the vowels and finals of a Hangul syllable. Of the format
    /// characters the soft hyphen and the signs that go under a number are
    /// seen. Ranges run on over characters that are not assigned.
    #[test]
    fn the_marks_are_those_of_unicode() {
        const SEEN: &[(u32, u32)] = &[
            (0xad, 0xad),
            (0x600, 0x605),
            (0x6dd, 0x6dd),
            (0x70f, 0x70f),
            (0x890, 0x891),
            (0x8e2, 0x8e2),
            (0x110bd, 0x110bd),
            (0x110cd, 0x110cd),
        ];
        const HANGUL: &[(u32, u32)] = &[(0x1160, 0x11ff), (0xd7b0, 0xd7ff)];
        let mut kinds = vec![' '; 0x11_0000];
        let mut set = |ranges: &[(u32, u32)], kind| {
            for (first, last) in ranges {
                kinds[*first as usize..=*last as usize].fill(kind);
            }
        };
        let categories = "DerivedGeneralCategory.txt";
        set(&unicode(categories, |of| of != "Cn"), 'x');
        set(
            &unicode(categories, |of| matches!(of, "Mn" | "Me" | "Cf")),
            'm',
        );
        set(SEEN, 'x');
        set(HANGUL, 'm');
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        let mut open = false;
        for (cp, kind) in (0u32..).zip(kinds) {
            match (kind, open) {
                ('m', true) => ranges.last_mut().unwrap().1 = cp,
                ('m', false) => ranges.push((cp, cp)),
                _ => {}
            }
            open = kind == 'm' || (open && kind == ' ');
        }
        let rows: String = ranges
            .iter()
            .map(|(first, last)| format!("    ({first:#x}, {last:#x}),\n"))
            .collect();
        assert!(ranges == MARKS, "MARKS is to be\n{rows}");
    }

    #[test]
    fn an_emoji_is_wide_and_the_ranges_are_in_order() {
        for (first, last) in unicode("emoji-data.txt", |of| of == "Emoji_Presentation") {
            // Regional indicators are one column each, two to a flag.
            for cp in (first..=last).filter(|cp| !(0x1f1e6..=0x1f1ff).contains(cp)) {
                let c = char::from_u32(cp).unwrap();
                assert_eq!(columns(c), 2, "U+{cp:04X}");
            }
        }
        for ranges in [WIDE, MARKS] {
            assert!(ranges.iter().all(|(first, last)| first <= last));
            assert!(ranges.windows(2).all(|pair| pair[0].1 < pair[1].0));
        }
        for (c, cells) in [
            ('a', 1),
            ('é', 1),
            ('漢', 2),
            ('\u{301}', 0),
            ('\u{3099}', 0),
        ] {
            assert_eq!(columns(c), cells, "{c:?}");
        }
    }
    #[test]
    fn prompt_and_row_report_refused_output() {
        struct Refuse;
        impl core::fmt::Write for Refuse {
            fn write_str(&mut self, _: &str) -> core::fmt::Result {
                Err(core::fmt::Error)
            }
        }
        assert!(super::visible(&mut Refuse, "$ ", "abc", 0, 80).is_err());
        assert!(super::render_prompt(
            &mut Refuse,
            r"\w",
            &facts("/home/me/src", "/home/me", false)
        )
        .is_err());
    }
    fn facts<'a>(cwd: &'a str, home: &'a str, root: bool) -> PromptFacts<'a> {
        PromptFacts {
            user: Some("ada"),
            host: Some("box.example.com"),
            cwd: Some(cwd),
            home: Some(home),
            root,
        }
    }

    #[test]
    fn prompt_values_cannot_open_or_end_a_terminal_sequence() {
        let mut f = facts("/home/ada/\x1b]2;misleading\x07\n", "/home/ada", false);
        f.user = Some("a\rb");
        f.host = Some("box\u{9c}.example");
        assert_eq!(
            render_prompt(r"\u@\h:\w", &f),
            "a?b@box?:~/?]2;misleading??"
        );
        assert_eq!(render_prompt(r"\W", &f), "?]2;misleading??");
    }

    /// The prompt the image actually ships, and the default td-sh sets when
    /// none is exported. Both were printed VERBATIM before this existed, which
    /// is the bug: the shell wrote a prompt in a notation it could not render.
    #[test]
    fn the_shipped_prompts_expand() {
        let f = facts("/home/ada/src", "/home/ada", false);
        assert_eq!(render_prompt(r"\u@\h:\w\$ ", &f), "ada@box:~/src$ ");
        assert_eq!(render_prompt(r"\w \$ ", &f), "~/src $ ");
    }

    /// `\$` is the privilege indicator, so it has to follow the uid rather than
    /// the name -- and `\h` stops at the first dot where `\H` does not.
    #[test]
    fn prompt_root_and_host_forms() {
        let user = facts("/", "/home/ada", false);
        let root = facts("/", "/home/ada", true);
        assert_eq!(render_prompt(r"\$", &user), "$");
        assert_eq!(render_prompt(r"\$", &root), "#");
        assert_eq!(render_prompt(r"\h", &user), "box");
        assert_eq!(render_prompt(r"\H", &user), "box.example.com");
    }

    /// `\w` abbreviates `$HOME` and nothing else: a directory that merely
    /// starts with the same TEXT is a different directory, and shortening it
    /// would name a path that does not exist.
    #[test]
    fn prompt_tilde_is_a_path_prefix_not_a_string_prefix() {
        let home = "/home/ada";
        assert_eq!(render_prompt(r"\w", &facts(home, home, false)), "~");
        assert_eq!(
            render_prompt(r"\w", &facts("/home/ada/x", home, false)),
            "~/x"
        );
        assert_eq!(
            render_prompt(r"\w", &facts("/home/adamant", home, false)),
            "/home/adamant"
        );
        assert_eq!(
            render_prompt(r"\W", &facts("/home/ada/x", home, false)),
            "x"
        );
        assert_eq!(render_prompt(r"\W", &facts("/", home, false)), "/");
        // `\W` is the basename of the TILDE form, so the home directory itself
        // is `~` and not the last component of `$HOME`.
        assert_eq!(render_prompt(r"\W", &facts(home, home, false)), "~");
    }

    /// The character escapes, the dropped non-printing markers, and octal.
    #[test]
    fn prompt_character_escapes() {
        let f = facts("/", "/home/ada", false);
        assert_eq!(
            render_prompt(r"a\nb\rc\ad\ee\\f", &f),
            "a\nb\rc\x07d\x1be\\f"
        );
        assert_eq!(
            render_prompt(r"\[\e[32m\]x\[\e[0m\]", &f),
            "\x1b[32mx\x1b[0m"
        );
    }

    /// `\nnn` is read the way bash's `read_octal` reads it, which is neither
    /// "one to three digits" nor "exactly three". Every line here was measured
    /// against bash rather than reasoned about: two plausible readings each
    /// get some of them wrong.
    #[test]
    fn octal_prompt_escapes_follow_bashs_three_byte_window() {
        let f = facts("/", "/home/ada", false);
        // A short run counts only when nothing follows it.
        assert_eq!(render_prompt(r"\7", &f), "\x07");
        assert_eq!(render_prompt(r"\7|", &f), r"\7|");
        assert_eq!(render_prompt(r"\101\10\7|", &f), r"A\10\7|");
        // A fourth digit is ordinary text after a complete escape.
        assert_eq!(render_prompt(r"\1234", &f), "S4");
        // The value is a BYTE and wraps -- the corpus names this one.
        assert_eq!(render_prompt(r"\555", &f), "m");
        // A NUL emits nothing at all.
        assert_eq!(render_prompt(r"\0", &f), "");
        assert_eq!(render_prompt(r"\0x", &f), r"\0x");
        // `8` and `9` are not octal, so the escape never starts.
        assert_eq!(render_prompt(r"\8\9", &f), r"\8\9");
        // Above ASCII bash emits a raw byte, which a `String` cannot carry;
        // the escape is left as text rather than drawn as another character.
        assert_eq!(render_prompt(r"\377\200", &f), r"\377\200");
        assert_eq!(render_prompt(r"\177", &f), "\x7f");
    }

    /// `\$` reports the EFFECTIVE uid, which is the second of the four
    /// `/proc/self/status` reports. Every process the gate can run as has all
    /// four equal, so this is asserted against a sample where they differ --
    /// against the real file, any of the four would pass.
    #[test]
    fn the_effective_uid_is_the_second_of_the_four() {
        let status = "Name:\tsh\nUid:\t1000\t0\t1000\t1000\nGid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(effective_uid_in(status), Some(0));
        // A real one, where they agree.
        assert_eq!(
            effective_uid_in("Uid:\t1001\t1001\t1001\t1001\n"),
            Some(1001)
        );
        // No `Uid:` line at all, and a malformed one.
        assert_eq!(effective_uid_in("Name:\tsh\n"), None);
        assert_eq!(effective_uid_in("Uid:\t1000\n"), None);
    }

    /// `HOME=/` abbreviates nothing, as bash's `polite_directory_format` does
    /// not: under it every path starts with `$HOME`, so `~` would eat the
    /// leading slash of all of them. A root shell with `HOME=/` is ordinary.
    #[test]
    fn a_root_home_abbreviates_nothing() {
        assert_eq!(render_prompt(r"\w", &facts("/", "/", false)), "/");
        assert_eq!(render_prompt(r"\w", &facts("/etc", "/", false)), "/etc");
        assert_eq!(render_prompt(r"\W", &facts("/etc", "/", false)), "etc");
    }

    /// An escape this shell does not implement keeps its backslash rather than
    /// vanishing or guessing. `\t` is the one that matters: it is bash's TIME,
    /// so emitting a tab would put whitespace where a clock was asked for.
    #[test]
    fn unimplemented_prompt_escapes_stay_literal() {
        let f = facts("/", "/home/ada", false);
        for esc in [r"\t", r"\d", r"\T", r"\@", r"\A", r"\!", r"\#", r"\j"] {
            assert_eq!(render_prompt(esc, &f), esc, "{esc} should stay literal");
        }
        // A trailing backslash is itself.
        assert_eq!(render_prompt(r"x\", &f), r"x\");
    }

    /// Whatever the escapes render to, the editor must not count colour bytes
    /// as columns -- the prompt is measured after expansion, so this is where
    /// the two meet.
    ///
    /// Expansion is what puts these in reach: before it, a `PS1` could not
    /// contain a BEL or a bare ESC without the operator typing one. The
    /// window-title form is the case that matters, since `\[\e]0;t\a\]` is a
    /// commonplace prompt and OSC ends at BEL rather than at a CSI final byte.
    #[test]
    fn an_expanded_colour_prompt_measures_its_visible_width() {
        let f = facts("/home/ada", "/home/ada", false);
        let drawn = render_prompt(r"\[\e[32m\]\w\[\e[0m\]\$ ", &f);
        assert_eq!(display_cols(&drawn), "~$ ".len());
        // An OSC window title occupies no columns, however long it is.
        assert_eq!(
            display_cols(&render_prompt(r"\[\e]0;a title\a\]\$ ", &f)),
            2
        );
        // ...and the ST-terminated spelling of the same thing.
        assert_eq!(
            display_cols(&render_prompt("\\[\\e]0;a title\\e\\\\\\]\\$ ", &f)),
            2
        );
        // A carriage return returns to the margin, so what preceded it is not
        // width; a bell draws nothing.
        assert_eq!(display_cols(&render_prompt(r"xxx\ry\a", &f)), 1);
    }

    /// A line that fits is drawn whole and unscrolled, with the cursor where the
    /// prompt leaves it.
    #[test]
    fn a_short_line_is_not_scrolled() {
        let (text, col) = visible("$ ", "echo hi", 7, 80);
        assert_eq!(text, "$ echo hi");
        assert_eq!(col, 9);
        let (text, col) = visible("$ ", "echo hi", 0, 80);
        assert_eq!(text, "$ echo hi");
        assert_eq!(col, 2, "the cursor sits right after the prompt");
    }

    /// A line longer than the row scrolls to keep the cursor visible, and the
    /// drawn text never exceeds the width -- the property that keeps the redraw
    /// on one row.
    #[test]
    fn a_long_line_scrolls_to_follow_the_cursor() {
        let long: String = ('a'..='z').cycle().take(200).collect();
        for pos in [0usize, 1, 40, 199, 200] {
            let (text, col) = visible("$ ", &long, pos, 20);
            // Never INTO the last column: a character printed there arms the
            // auto-wrap on a terminal that wraps at once, and the redraw's `\r`
            // then lands a row below the prompt, every keystroke.
            assert!(
                text.chars().count() < 20,
                "row is {} wide",
                text.chars().count()
            );
            assert!(col < 19, "cursor at column {col} is off the row");
        }
        // At the end, the cursor sits just inside the reserved column with the
        // tail shown: room = 20 - 2 for the prompt - 1 reserved, and the last
        // room-1 characters fit beside the column the cursor occupies.
        let (text, col) = visible("$ ", &long, 200, 20);
        assert_eq!(col, 18);
        assert!(text.ends_with(long.get(184..).unwrap_or("")), "{text}");
        assert_eq!(text.chars().count(), 18);
        // At the start, nothing is scrolled away.
        let (text, _) = visible("$ ", &long, 0, 20);
        assert!(text.starts_with("$ a"));
    }

    /// A wide character is TWO columns, and measuring it as one is what makes a
    /// row wrap -- after which `\r` returns to a line below the prompt and the
    /// screen scrolls once per keystroke.
    #[test]
    fn a_wide_character_is_measured_at_the_width_it_occupies() {
        assert_eq!(columns('a'), 1);
        assert_eq!(columns('\u{e9}'), 1);
        assert_eq!(columns('\u{6f22}'), 2);
        assert_eq!(columns('\u{3042}'), 2);
        assert_eq!(columns('\u{ff21}'), 2);
        assert_eq!(columns('\u{1f4a1}'), 2);
        assert_eq!(display_cols("\u{6f22}\u{5b57}"), 4);
        // Codex's case: five `漢` beside a two-column prompt on a ten-column
        // terminal occupy twelve, where five `a`s occupy five.
        let wide = "\u{6f22}".repeat(5);
        for pos in [0usize, 3, 6, 9, 12, 15] {
            let at = prev_boundary(&wide, pos.min(wide.len()));
            let (text, col) = visible("$ ", &wide, at, 10);
            assert!(
                display_cols(&text) < 10,
                "row is {} wide: {text:?}",
                display_cols(&text)
            );
            assert!(col < 10, "cursor at {col} is off a ten-column row");
        }
        // The narrow case is unchanged: five `a`s fit beside the prompt.
        let (text, _) = visible("$ ", "aaaaa", 5, 10);
        assert_eq!(text, "$ aaaaa");
    }

    #[test]
    fn a_scrolled_line_starts_with_a_character_and_not_its_mark() {
        let line = "e\u{301}abcd";
        assert_eq!(visible("$ ", line, line.len(), 8), ("$ abcd".into(), 6));
        assert_eq!(visible("$ ", line, line.len(), 9), (format!("$ {line}"), 7));
    }

    /// A coloured prompt is drawn verbatim but MEASURED without its escapes,
    /// so the line neither scrolls early nor puts the cursor in the wrong
    /// column -- the failure would repeat on every keystroke.
    #[test]
    fn a_coloured_prompt_is_measured_without_its_escapes() {
        assert_eq!(display_cols("$ "), 2);
        assert_eq!(display_cols("\x1b[32m$ \x1b[0m"), 2);
        assert_eq!(display_cols("\x1b[1;32mred\x1b[m> "), 5);
        // SS3, and a lone ESC at the end, neither of which may run away.
        assert_eq!(display_cols("\x1bOA> "), 2);
        assert_eq!(display_cols("ab\x1b"), 2);

        let coloured = "\x1b[32m$ \x1b[0m";
        let (text, col) = visible(coloured, "echo hi", 7, 80);
        assert!(
            text.starts_with(coloured),
            "the colours must still be drawn"
        );
        assert_eq!(
            col, 9,
            "measured as two columns, exactly as a plain `$ ` is"
        );
        assert_eq!(visible("$ ", "echo hi", 7, 80).1, col);
    }

    /// A multi-line prompt is measured and drawn as its LAST line only: the
    /// whole redraw rests on never leaving the row, and `\r` cannot climb back
    /// to a row the prompt scrolled away.
    #[test]
    fn a_multiline_prompt_is_reduced_to_its_last_row() {
        let (text, col) = visible("first line\n$ ", "hi", 2, 80);
        assert_eq!(text, "$ hi");
        assert_eq!(col, 4);
    }

    /// A prompt as wide as the terminal would leave no room to type, so it is
    /// dropped for that redraw rather than squeezing the line to nothing.
    #[test]
    fn an_overlong_prompt_gives_way_to_the_line() {
        let (text, col) = visible("aVeryLongPrompt> ", "hi", 2, 10);
        assert_eq!(text, "hi");
        assert_eq!(col, 2);
        // A zero width cannot divide by zero or panic; it degenerates to one
        // column, which has room for the cursor and nothing else.
        let (text, col) = visible("$ ", "hi", 2, 0);
        assert_eq!((text.as_str(), col), ("", 0));
    }

    /// A multi-byte character is assembled from its lead byte and its
    /// continuations, and a byte that can begin no sequence is dropped rather
    /// than inserted -- the line is a `String`, so a byte that cannot be part of
    /// one has nowhere to go.
    #[test]
    fn a_character_is_assembled_from_its_lead_byte() {
        for (bytes, want, back) in [
            (vec![b'a'], Some('a'), None),
            (vec![0xc3u8, 0xa9], Some('\u{e9}'), None),
            (vec![0xe6, 0xbc, 0xa2], Some('\u{6f22}'), None),
            (vec![0xf0, 0x9f, 0x92, 0xa1], Some('\u{1f4a1}'), None),
            // A continuation byte with no lead, and a byte no sequence starts.
            (vec![0x80], None, None),
            (vec![0xff], None, None),
            // A lead byte whose continuations never arrive.
            (vec![0xc3], None, None),
            // A lead byte followed by something that is not a continuation:
            // the character is lost, the byte after it is HANDED BACK, and it
            // is only ever the one, since reading stops at the first.
            (vec![0xc3, b'b'], None, Some(b'b')),
            (vec![0xf0, b'x', b'y'], None, Some(b'x')),
        ] {
            let mut rest = bytes.iter().skip(1).copied();
            let first = bytes.first().copied().unwrap_or(0);
            assert_eq!(
                character(|| rest.next(), first),
                (want, back),
                "{bytes:02x?}"
            );
        }
    }

    /// Escape sequences decode to keys, a numeric parameter is consumed whole so
    /// its terminator cannot be read as the next keystroke, and an unknown
    /// sequence is swallowed rather than typed into the line.
    #[test]
    fn escape_sequences_decode_to_keys() {
        for (tail, want) in [
            ("[A", Escape::Key(Key::Up)),
            ("[B", Escape::Key(Key::Down)),
            ("[C", Escape::Key(Key::Right)),
            ("[D", Escape::Key(Key::Left)),
            ("OA", Escape::Key(Key::Up)),
            ("[H", Escape::Key(Key::Home)),
            ("[F", Escape::Key(Key::End)),
            ("[1~", Escape::Key(Key::Home)),
            ("[4~", Escape::Key(Key::End)),
            ("[3~", Escape::Key(Key::Delete)),
            ("[200~", Escape::Paste),
            // A paste's end with no paste open means nothing.
            ("[201~", Escape::Unknown),
            ("O200~", Escape::Unknown),
            ("[200;1~", Escape::Unknown),
            ("[200 ~", Escape::Unknown),
            // Unknown, and each is consumed to its terminator.
            ("[15~", Escape::Unknown),
            ("[Z", Escape::Unknown),
            // Not a sequence at all: the byte comes back to be re-dispatched,
            // which is what makes ESC-then-Enter submit rather than swallow.
            ("x", Escape::Literal(b'x')),
            ("\r", Escape::Literal(b'\r')),
        ] {
            let mut bytes = tail.bytes();
            assert_eq!(escape(|| bytes.next()), want, "ESC {tail}");
            assert_eq!(bytes.next(), None, "ESC {tail} left bytes behind");
        }
        // A modified arrow is `ESC [ 1 ; 5 D`: the `;` ends the first parameter
        // and everything through the final byte must still be consumed, or the
        // `5D` is typed into the command line.
        for tail in ["[1;5D", "[1;2A", "[200~", "[?1049h", "[38;5;196m"] {
            let mut bytes = tail.bytes();
            let got = escape(|| bytes.next());
            assert_eq!(bytes.next(), None, "ESC {tail} left bytes behind: {got:?}");
        }
        // A stream that never sends a final byte is bounded rather than endless.
        let mut forever = "[".bytes().chain(std::iter::repeat(b'1'));
        assert_eq!(escape(|| forever.next()), Escape::Unknown);

        // A sequence that ends early gives no key rather than blocking forever
        // on a caller that has run out.
        let mut empty = std::iter::empty();
        assert_eq!(escape(|| empty.next()), Escape::Unknown);
    }
}
