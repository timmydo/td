use crate::Encoding;

/// At most four scalars from one input byte (GB18030 error recovery can replay
/// three buffered bytes). Unused slots are private; iteration never exposes them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Decoded {
    scalars: [char; 4],
    len: usize,
    pub had_errors: bool,
}
impl Decoded {
    const fn new() -> Self {
        Self {
            scalars: ['\0'; 4],
            len: 0,
            had_errors: false,
        }
    }
    pub fn chars(&self) -> impl Iterator<Item = char> + '_ {
        self.scalars.iter().copied().take(self.len)
    }
    fn emit(&mut self, value: Option<char>) {
        self.had_errors |= value.is_none();
        if let Some(slot) = self.scalars.get_mut(self.len) {
            *slot = value.unwrap_or('\u{fffd}');
            self.len += 1;
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Finished;
impl core::fmt::Display for Finished {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("decoder already finished")
    }
}
impl core::error::Error for Finished {}

/// What one step of decoding gives: nothing (an ISO-2022-JP escape that
/// only changes its mode), a scalar or an error, or two scalars (Big5's
/// four pointers that map to a letter and a combining mark).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Out {
    Nothing,
    One(Option<char>),
    Two(char, char),
}

/// ISO-2022-JP's modes, an escape choosing each (the Encoding Standard's
/// decoder states but those an escape passes through).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Ascii,
    Roman,
    Katakana,
    /// JIS X 0208's two-byte characters.
    Lead,
}

/// Fixed-state scalar decoder. Feed bytes with push, drain each returned batch,
/// then finish exactly at end of stream. Chunk boundaries have no significance.
/// No normalization, BOM stripping, filtering, I/O or allocation is performed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Decoder {
    encoding: Encoding,
    pending: [u8; 4],
    len: usize,
    replacement_seen: bool,
    finished: bool,
    /// ISO-2022-JP's mode, and its output flag: set by an escape, unset by
    /// anything else, so two escapes in a row are an error.
    mode: Mode,
    escaped: bool,
}
impl Decoder {
    pub const fn new(encoding: Encoding) -> Self {
        Self {
            encoding,
            pending: [0; 4],
            len: 0,
            replacement_seen: false,
            finished: false,
            mode: Mode::Ascii,
            escaped: false,
        }
    }
    pub fn push(&mut self, byte: u8) -> Result<Decoded, Finished> {
        if self.finished {
            return Err(Finished);
        }
        // Every incomplete sequence has at most three bytes.
        if let Some(slot) = self.pending.get_mut(self.len) {
            *slot = byte;
            self.len += 1;
        }
        let mut out = Decoded::new();
        while self.len != 0 {
            let Some((consumed, value)) = self.step() else {
                break;
            };
            self.pending.rotate_left(consumed);
            self.len -= consumed;
            match value {
                Out::Nothing => {}
                Out::One(value) => {
                    if self.encoding != Encoding::Replacement || !self.replacement_seen {
                        out.emit(value);
                    }
                    self.replacement_seen = true;
                }
                Out::Two(first, second) => {
                    out.emit(Some(first));
                    out.emit(Some(second));
                }
            }
        }
        Ok(out)
    }
    /// Bytes pushed and not yet decoded: an unfinished sequence, at most three.
    /// The bytes before them are all in batches already returned.
    pub const fn pending(&self) -> usize {
        self.len
    }
    /// Flush an incomplete sequence as one replacement; subsequent calls are inert.
    /// An ISO-2022-JP escape cut after its second byte is an error and that
    /// byte decoded in the mode, as the Encoding Standard prepends it.
    pub fn finish(&mut self) -> Decoded {
        let mut out = Decoded::new();
        if self.len != 0 {
            out.emit(None);
            let [escape, second, ..] = self.pending;
            if self.encoding == Encoding::Iso2022Jp && self.len == 2 && escape == 0x1b {
                // In JIS X 0208's mode it is a lead the stream ends
                // after, an error too, as `iso_2022_jp_byte` reads it.
                out.emit(iso_2022_jp_byte(self.mode, second));
            }
            self.len = 0;
        }
        self.finished = true;
        out
    }
    fn step(&mut self) -> Option<(usize, Out)> {
        let [a, b, c, d] = self.pending;
        match self.encoding {
            Encoding::Big5 => {
                if a < 128 {
                    return Some((1, Out::One(Some(char::from(a)))));
                }
                if !(0x81..=0xfe).contains(&a) {
                    return Some((1, Out::One(None)));
                }
                if self.len < 2 {
                    return None;
                }
                let value = if (0x40..=0x7e).contains(&b) || (0xa1..=0xfe).contains(&b) {
                    let pointer = u32::from(a - 0x81) * 157
                        + u32::from(b - if b < 0x7f { 0x40 } else { 0x62 });
                    match pointer {
                        1133 => return Some((2, Out::Two('\u{ca}', '\u{304}'))),
                        1135 => return Some((2, Out::Two('\u{ca}', '\u{30c}'))),
                        1164 => return Some((2, Out::Two('\u{ea}', '\u{304}'))),
                        1166 => return Some((2, Out::Two('\u{ea}', '\u{30c}'))),
                        _ => lookup(include_bytes!("../data/big5.bin"), pointer),
                    }
                } else {
                    None
                };
                return Some((
                    if value.is_none() && b < 128 { 1 } else { 2 },
                    Out::One(value),
                ));
            }
            Encoding::EucJp => {
                if a < 128 {
                    return Some((1, Out::One(Some(char::from(a)))));
                }
                if a != 0x8e && a != 0x8f && !(0xa1..=0xfe).contains(&a) {
                    return Some((1, Out::One(None)));
                }
                if self.len < 2 {
                    return None;
                }
                let row = |byte: u8| (0xa1..=0xfe).contains(&byte);
                let (consumed, value) = if a == 0x8e {
                    let kana = (0xa1..=0xdf).contains(&b);
                    (
                        2,
                        kana.then(|| char::from_u32(0xff61 - 0xa1 + u32::from(b)))
                            .flatten(),
                    )
                } else if a == 0x8f && row(b) {
                    // JIS X 0212, a third byte after its own lead.
                    if self.len < 3 {
                        return None;
                    }
                    let value = if row(c) {
                        lookup(
                            include_bytes!("../data/jis0212.bin"),
                            u32::from(b - 0xa1) * 94 + u32::from(c - 0xa1),
                        )
                    } else {
                        None
                    };
                    return Some((
                        if value.is_none() && c < 128 { 2 } else { 3 },
                        Out::One(value),
                    ));
                } else if a != 0x8f && row(b) {
                    (
                        2,
                        lookup(
                            include_bytes!("../data/jis0208.bin"),
                            u32::from(a - 0xa1) * 94 + u32::from(b - 0xa1),
                        ),
                    )
                } else {
                    (2, None)
                };
                // A byte that ends no character, if ASCII, is read again.
                return Some((
                    if value.is_none() && b < 128 {
                        1
                    } else {
                        consumed
                    },
                    Out::One(value),
                ));
            }
            Encoding::Iso2022Jp => return self.iso_2022_jp(),
            _ => {}
        }
        let out = self.step_single(a, b, c, d)?;
        Some((out.0, Out::One(out.1)))
    }
    /// One ISO-2022-JP step: an escape changing the mode (an error if the
    /// last thing was an escape too), or a byte or pair in the mode. An
    /// escape it does not know is an error for its ESC alone, the bytes
    /// after it read again in the mode.
    fn iso_2022_jp(&mut self) -> Option<(usize, Out)> {
        let [a, b, c, _] = self.pending;
        if a == 0x1b {
            if self.len < 2 {
                return None;
            }
            if b != 0x24 && b != 0x28 {
                self.escaped = false;
                return Some((1, Out::One(None)));
            }
            if self.len < 3 {
                return None;
            }
            let mode = match (b, c) {
                (0x28, 0x42) => Mode::Ascii,
                (0x28, 0x4a) => Mode::Roman,
                (0x28, 0x49) => Mode::Katakana,
                (0x24, 0x40 | 0x42) => Mode::Lead,
                _ => {
                    self.escaped = false;
                    return Some((1, Out::One(None)));
                }
            };
            self.mode = mode;
            let twice = self.escaped;
            self.escaped = true;
            return Some((3, if twice { Out::One(None) } else { Out::Nothing }));
        }
        self.escaped = false;
        if self.mode != Mode::Lead {
            return Some((1, Out::One(iso_2022_jp_byte(self.mode, a))));
        }
        if !(0x21..=0x7e).contains(&a) {
            return Some((1, Out::One(None)));
        }
        if self.len < 2 {
            return None;
        }
        // An escape in place of the trail byte: the lead is an error, the
        // escape read next.
        if b == 0x1b {
            return Some((1, Out::One(None)));
        }
        let value = if (0x21..=0x7e).contains(&b) {
            lookup(
                include_bytes!("../data/jis0208.bin"),
                u32::from(a - 0x21) * 94 + u32::from(b - 0x21),
            )
        } else {
            None
        };
        Some((2, Out::One(value)))
    }
    fn step_single(&self, a: u8, b: u8, c: u8, d: u8) -> Option<(usize, Option<char>)> {
        if let Some(table) = self.encoding.single_byte() {
            return Some((
                1,
                if a < 128 {
                    Some(char::from(a))
                } else {
                    lookup(table, u32::from(a - 128))
                },
            ));
        }
        match self.encoding {
            Encoding::Utf8 => {
                let bytes = self.pending.get(..self.len)?;
                match core::str::from_utf8(bytes) {
                    Ok(s) => s.chars().next().map(|ch| (ch.len_utf8(), Some(ch))),
                    Err(e) if e.valid_up_to() != 0 => Some((1, Some(char::from(a)))),
                    Err(e) => e.error_len().map(|n| (n, None)),
                }
            }
            Encoding::Utf16Le | Encoding::Utf16Be => {
                if self.len < 2 {
                    return None;
                }
                let unit = if self.encoding == Encoding::Utf16Le {
                    u16::from_le_bytes
                } else {
                    u16::from_be_bytes
                };
                let first = unit([a, b]);
                match first {
                    0xd800..=0xdbff => {
                        if self.len < 4 {
                            return None;
                        }
                        let second = unit([c, d]);
                        if (0xdc00..=0xdfff).contains(&second) {
                            Some((
                                4,
                                char::from_u32(
                                    0x10000
                                        + ((u32::from(first) - 0xd800) << 10)
                                        + u32::from(second)
                                        - 0xdc00,
                                ),
                            ))
                        } else {
                            Some((2, None))
                        }
                    }
                    _ => Some((2, char::from_u32(u32::from(first)))),
                }
            }
            Encoding::Replacement => Some((1, None)),
            Encoding::UserDefined => Some((
                1,
                char::from_u32(if a < 128 {
                    u32::from(a)
                } else {
                    0xf780 + u32::from(a - 128)
                }),
            )),
            Encoding::ShiftJis => {
                if a <= 0x80 {
                    return Some((1, Some(char::from(a))));
                }
                if (0xa1..=0xdf).contains(&a) {
                    return Some((1, char::from_u32(0xff61 + u32::from(a - 0xa1))));
                }
                if !(0x81..=0x9f).contains(&a) && !(0xe0..=0xfc).contains(&a) {
                    return Some((1, None));
                }
                if self.len < 2 {
                    return None;
                }
                let value = if (0x40..=0x7e).contains(&b) || (0x80..=0xfc).contains(&b) {
                    let pointer = u32::from(a - if a < 0xa0 { 0x81 } else { 0xc1 }) * 188
                        + u32::from(b - if b < 0x7f { 0x40 } else { 0x41 });
                    if (8836..=10715).contains(&pointer) {
                        char::from_u32(0xe000 + pointer - 8836)
                    } else {
                        lookup(include_bytes!("../data/jis0208.bin"), pointer)
                    }
                } else {
                    None
                };
                Some((if value.is_none() && b < 128 { 1 } else { 2 }, value))
            }
            Encoding::EucKr | Encoding::Gbk | Encoding::Gb18030 => {
                if a < 128 {
                    return Some((1, Some(char::from(a))));
                }
                let korean = self.encoding == Encoding::EucKr;
                if !korean && a == 0x80 {
                    return Some((1, Some('€')));
                }
                if !(0x81..=0xfe).contains(&a) {
                    return Some((1, None));
                }
                if self.len < 2 {
                    return None;
                }
                if !korean && b.is_ascii_digit() {
                    if self.len < 3 {
                        return None;
                    }
                    if !(0x81..=0xfe).contains(&c) {
                        return Some((1, None));
                    }
                    if self.len < 4 {
                        return None;
                    }
                    if !d.is_ascii_digit() {
                        return Some((1, None));
                    }
                    let pointer = u32::from(a - 0x81) * 12600
                        + u32::from(b - 0x30) * 1260
                        + u32::from(c - 0x81) * 10
                        + u32::from(d - 0x30);
                    return Some((4, gb_range(pointer)));
                }
                let value = if korean {
                    if (0x41..=0xfe).contains(&b) {
                        lookup(
                            include_bytes!("../data/euc-kr.bin"),
                            u32::from(a - 0x81) * 190 + u32::from(b - 0x41),
                        )
                    } else {
                        None
                    }
                } else if (0x40..=0x7e).contains(&b) || (0x80..=0xfe).contains(&b) {
                    lookup(
                        include_bytes!("../data/gb18030.bin"),
                        u32::from(a - 0x81) * 190
                            + u32::from(b - if b < 0x7f { 0x40 } else { 0x41 }),
                    )
                } else {
                    None
                };
                Some((if value.is_none() && b < 128 { 1 } else { 2 }, value))
            }
            // All remaining variants were handled by single_byte above.
            _ => Some((1, None)),
        }
    }
}
/// An ISO-2022-JP byte in a one-byte mode: ASCII's but for shift out and
/// shift in; JIS X 0201 Roman's, its yen sign and overline in ASCII's
/// backslash and tilde; or a halfwidth katakana. In JIS X 0208's mode,
/// nothing: a byte alone there is a lead with no trail, which `finish`
/// relies on.
fn iso_2022_jp_byte(mode: Mode, byte: u8) -> Option<char> {
    match (mode, byte) {
        (_, 0x0e | 0x0f | 0x1b) => None,
        (Mode::Roman, 0x5c) => Some('\u{a5}'),
        (Mode::Roman, 0x7e) => Some('\u{203e}'),
        (Mode::Ascii | Mode::Roman, 0..=0x7f) => Some(char::from(byte)),
        (Mode::Katakana, 0x21..=0x5f) => char::from_u32(0xff61 - 0x21 + u32::from(byte)),
        _ => None,
    }
}
fn word(bytes: &[u8], position: usize) -> Option<u32> {
    let start = position.checked_mul(4)?;
    let bytes: [u8; 4] = bytes.get(start..start.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}
fn lookup(bytes: &[u8], pointer: u32) -> Option<char> {
    char::from_u32(word(bytes, usize::try_from(pointer).ok()?)?)
}
fn gb_range(pointer: u32) -> Option<char> {
    if (39420..189000).contains(&pointer) || pointer > 1237575 {
        return None;
    }
    if pointer == 7457 {
        return Some('\u{e7c7}');
    }
    let data = include_bytes!("../data/gb18030-ranges.bin");
    let mut low = 0;
    let mut high = data.len() / 8;
    while low < high {
        let middle = low + (high - low) / 2;
        if word(data, middle * 2)? <= pointer {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    let index = low.checked_sub(1)? * 2;
    char::from_u32(word(data, index + 1)? + pointer - word(data, index)?)
}
