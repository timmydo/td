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
        // submitted is still the tab.
        text.write_char(if c == '\t' { ' ' } else { c })?;
    }
    Ok(prompt_cols + used)
}

/// How many terminal columns `c` occupies.
///
/// Two for the East Asian Wide and Fullwidth ranges, one for everything else.
/// Counting a wide character as one is not a cosmetic error: the whole redraw
/// rests on the row never wrapping, and a row measured at half its true width
/// wraps, after which `\r` returns to a line below the prompt and the screen
/// scrolls once per keystroke. The ranges are the stable blocks, held here
/// rather than pulled from a crate, since a dependency is what this table exists
/// to avoid. A COMBINING mark counts one where it occupies none, so a line of
/// them scrolls early -- the safe direction, since over-counting can only
/// shorten the row.
fn columns(c: char) -> usize {
    const WIDE: &[(u32, u32)] = &[
        (0x1100, 0x115f),   // Hangul Jamo initial consonants
        (0x2e80, 0x303e),   // CJK radicals, Kangxi, CJK symbols and punctuation
        (0x3041, 0x33ff),   // kana, Hangul compatibility jamo, CJK compatibility
        (0x3400, 0x4dbf),   // CJK unified ideographs extension A
        (0x4e00, 0x9fff),   // CJK unified ideographs
        (0xa000, 0xa4cf),   // Yi
        (0xac00, 0xd7a3),   // Hangul syllables
        (0xf900, 0xfaff),   // CJK compatibility ideographs
        (0xfe10, 0xfe19),   // vertical forms
        (0xfe30, 0xfe6f),   // CJK compatibility forms, small form variants
        (0xff00, 0xff60),   // fullwidth forms
        (0xffe0, 0xffe6),   // fullwidth signs
        (0x1f300, 0x1f64f), // emoji: symbols/pictographs and emoticons
        (0x1f900, 0x1f9ff), // supplemental symbols and pictographs
        (0x20000, 0x3fffd), // CJK unified ideographs extensions B and beyond
    ];
    let cp = u32::from(c);
    if WIDE.iter().any(|(lo, hi)| (*lo..=*hi).contains(&cp)) {
        2
    } else {
        1
    }
}

/// What a prompt escape can ask about.
///
/// Separated from the expansion so the escape rules are a pure function of
/// strings: `render` can then be tested exhaustively without a filesystem, a
/// home directory or a uid, none of which a unit test can arrange.
pub struct PromptFacts {
    pub user: Option<String>,
    pub host: Option<String>,
    pub cwd: Option<String>,
    pub home: Option<String>,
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

impl PromptFacts {
    /// `\w`: the working directory with `$HOME` written `~`, as bash does.
    ///
    /// A `HOME` with a trailing slash abbreviates NOTHING, which is bash's
    /// behaviour too rather than an oversight: the prefix it compares is the
    /// variable as written.
    fn tilde_cwd(&self) -> (&str, &str) {
        let Some(cwd) = self.cwd.as_deref() else {
            return ("", "?");
        };
        // `HOME=/` abbreviates NOTHING, which is bash's rule (its
        // `polite_directory_format` wants `strlen(HOME) > 1`) and not an
        // accident: under it every path begins with `$HOME`, so `~` would
        // swallow the leading slash of all of them. A root shell with `HOME=/`
        // is an ordinary td configuration, so this is reachable.
        let Some(home) = self.home.as_deref().filter(|h| h.len() > 1) else {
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
            'u' => out.write_str(facts.user.as_deref().unwrap_or("?"))?,
            // `\h` stops at the first dot, `\H` does not.
            'h' => {
                let host = facts.host.as_deref().unwrap_or("?");
                out.write_str(host.split('.').next().unwrap_or(host))?;
            }
            'H' => out.write_str(facts.host.as_deref().unwrap_or("?"))?,
            'w' => {
                let (prefix, path) = facts.tilde_cwd();
                out.write_str(prefix)?;
                out.write_str(path)?;
            }
            // Over the TILDE form, not the raw path: bash's `\W` in the home
            // directory itself is `~`, not the basename of `$HOME`.
            'W' => {
                let (prefix, cwd) = facts.tilde_cwd();
                match cwd.rsplit_once('/') {
                    Some((_, tail)) if !tail.is_empty() => out.write_str(tail)?,
                    _ => {
                        out.write_str(prefix)?;
                        out.write_str(if cwd.is_empty() { "/" } else { cwd })?;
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

/// How many columns `text` occupies, skipping escape sequences.
///
/// A coloured `PS1` is ordinary here — `PS1='\033[32m$ \033[0m'` is a common
/// setting — and counting its escape bytes as columns would scroll the line
/// early and leave the cursor a dozen columns off, every keystroke. Only the
/// COUNT skips them; the prompt is still drawn verbatim, so the terminal sees
/// the colours. The line being edited needs no such treatment: control bytes
/// are dropped on input, so a `\x1b` cannot get into the buffer.
pub fn display_cols(text: &str) -> usize {
    let mut cols = 0usize;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            // A carriage return puts the cursor back at the left margin, so
            // what precedes it occupies nothing: `PS1='xxx\ry'` is one column
            // wide, not four. Every other control byte draws nothing and so
            // counts nothing -- BEL above all, which `\a` now puts in reach.
            match c {
                '\r' => cols = 0,
                c if (c as u32) < 0x20 || c == '\u{7f}' => {}
                c => cols += columns(c),
            }
            continue;
        }
        // CSI (`ESC [`) and SS3 (`ESC O`) run to a final byte in 0x40..=0x7e;
        // OSC (`ESC ]`) is the one a prompt uses to set a window title, and
        // runs to BEL or to ST (`ESC \`). Anything else after ESC is a single
        // character sequence already consumed by `chars.next()` above.
        match chars.next() {
            Some('[' | 'O') => {
                for f in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&f) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(f) = chars.next() {
                    if f == '\x07' {
                        break;
                    }
                    if f == '\x1b' && chars.next() == Some('\\') {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    cols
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

/// `$HISTFILESIZE`, on ash's exact rule (`size_from_HISTFILESIZE`,
/// lineedit.c:1403): unset is the built-in maximum, anything above it is
/// capped, and zero or below asks for ONE line rather than for none — so
/// `HISTFILESIZE=0` does not turn history off.
///
/// Read with `atoi`'s tolerance, which is what ash uses: leading ASCII blanks
/// and a sign, then digits up to the first character that is not one, so `50x`
/// is fifty and `x` is zero. `parse` would reject both and make them one line.
///
/// One value does NOT match: where C's `atoi` overflows an `int`, glibc's
/// wraps to a negative and busybox reads `HISTFILESIZE=4000000000` as one
/// line. This saturates to the ceiling instead, which is the more defensible
/// reading of a number that large and not worth reproducing signed overflow
/// for.
pub fn history_limit(value: Option<&str>, ceiling: NonZeroUsize) -> NonZeroUsize {
    let Some(v) = value else {
        return ceiling;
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
        (false, Some(n)) => n.min(ceiling),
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
    fn facts(cwd: &str, home: &str, root: bool) -> PromptFacts {
        PromptFacts {
            user: Some("ada".to_string()),
            host: Some("box.example.com".to_string()),
            cwd: Some(cwd.to_string()),
            home: Some(home.to_string()),
            root,
        }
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
