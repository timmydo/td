//! HPACK (RFC 7541): header block decoding and encoding over dynamic
//! tables held in caller-sized storage.

pub mod huffman;
pub mod table;

use crate::TooSmall;
use huffman::HuffmanError;
use table::{lookup, DynamicTable, ENTRY_OVERHEAD, STATIC};

/// `SETTINGS_HEADER_TABLE_SIZE`'s initial value: the decoder's maximum
/// table size until a SETTINGS frame changes it.
pub const DEFAULT_TABLE_SIZE: usize = 4096;

/// The most octets after the first an integer may take: enough for any
/// value below 2^28, which is past every bound here.
const INTEGER_CONTINUATIONS: usize = 4;

/// Why a header block was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeError {
    /// The block ends inside a representation.
    Truncated,
    /// An integer longer than `INTEGER_CONTINUATIONS` continuation octets.
    Integer,
    /// Index 0, or one past the static and dynamic tables.
    Index,
    /// A Huffman string that is not a valid coding.
    Huffman(HuffmanError),
    /// A dynamic table size update after a field, or over the size the
    /// decoder's owner allows.
    SizeUpdate,
    /// The caller's scratch is smaller than the table's maximum size.
    Scratch,
    /// The decoded list passed `Limits::max_list_size`.
    ListTooLarge,
    /// The decoded list passed `Limits::max_fields`.
    TooManyFields,
    /// One field's name and value do not fit the caller's scratch.
    FieldTooLarge,
    /// The caller's sink refused a field, for the reason given.
    Refused(&'static str),
}

impl DecodeError {
    /// Whether the decoder's table may now differ from the encoder's: a
    /// COMPRESSION_ERROR, which ends the connection. Otherwise the whole
    /// block was decoded and the table is in step; only the header list
    /// was refused.
    #[must_use]
    pub const fn is_compression_error(self) -> bool {
        !matches!(
            self,
            DecodeError::ListTooLarge
                | DecodeError::TooManyFields
                | DecodeError::FieldTooLarge
                | DecodeError::Refused(_)
        )
    }
}

/// Bounds on one decoded header list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    /// The list's size as `SETTINGS_MAX_HEADER_LIST_SIZE` counts it: each
    /// field's name and value lengths plus 32.
    pub max_list_size: usize,
    /// Fields in the list, pseudo-header fields included.
    pub max_fields: usize,
}

/// Read an integer with an `prefix`-bit prefix (RFC 7541, "Integer
/// Representation") from the front of `input`: its value and the octets
/// it took.
pub fn decode_integer(input: &[u8], prefix: u8) -> Result<(usize, usize), DecodeError> {
    let (&first, rest) = input.split_first().ok_or(DecodeError::Truncated)?;
    let max = (1usize << prefix) - 1;
    let mut value = usize::from(first) & max;
    if value < max {
        return Ok((value, 1));
    }
    let mut shift = 0u32;
    for (taken, &octet) in rest.iter().enumerate() {
        if taken >= INTEGER_CONTINUATIONS {
            return Err(DecodeError::Integer);
        }
        value = value
            .checked_add(usize::from(octet & 0x7f) << shift)
            .ok_or(DecodeError::Integer)?;
        shift += 7;
        if octet & 0x80 == 0 {
            return Ok((value, taken + 2));
        }
    }
    if rest.len() >= INTEGER_CONTINUATIONS {
        return Err(DecodeError::Integer);
    }
    Err(DecodeError::Truncated)
}

/// Write `value` with a `prefix`-bit prefix, the first octet's other bits
/// being `flags`, returning the octets written.
pub fn encode_integer(
    out: &mut [u8],
    value: usize,
    prefix: u8,
    flags: u8,
) -> Result<usize, TooSmall> {
    let max = (1usize << prefix) - 1;
    let mut slots = out.iter_mut();
    let first = slots.next().ok_or(TooSmall)?;
    if value < max {
        *first = flags | value as u8;
        return Ok(1);
    }
    *first = flags | max as u8;
    let mut rest = value - max;
    let mut written = 1;
    loop {
        let slot = slots.next().ok_or(TooSmall)?;
        written += 1;
        if rest < 0x80 {
            *slot = rest as u8;
            return Ok(written);
        }
        *slot = (rest & 0x7f) as u8 | 0x80;
        rest >>= 7;
    }
}

/// Where a decoded string lies.
#[derive(Clone, Copy)]
enum Text {
    Static(&'static [u8]),
    Block(usize, usize),
    Scratch(usize, usize),
    /// Longer than the scratch could hold.
    Oversized(usize),
}

fn resolve<'a>(text: Text, block: &'a [u8], scratch: &'a [u8]) -> &'a [u8] {
    match text {
        Text::Static(bytes) => bytes,
        Text::Block(start, end) => block.get(start..end).unwrap_or_default(),
        Text::Scratch(start, end) => scratch.get(start..end).unwrap_or_default(),
        Text::Oversized(_) => &[],
    }
}

fn text_len(text: Text) -> usize {
    match text {
        Text::Static(bytes) => bytes.len(),
        Text::Block(start, end) | Text::Scratch(start, end) => end.saturating_sub(start),
        Text::Oversized(len) => len,
    }
}

/// Read a string literal at `*pos`, Huffman strings decoded into
/// `scratch` from `at`, and advance `*pos` past it.
fn read_string(
    block: &[u8],
    pos: &mut usize,
    scratch: &mut [u8],
    at: usize,
) -> Result<Text, DecodeError> {
    let rest = block.get(*pos..).ok_or(DecodeError::Truncated)?;
    let huffman = rest.first().is_some_and(|&b| b & 0x80 != 0);
    let (length, taken) = decode_integer(rest, 7)?;
    let start = pos.checked_add(taken).ok_or(DecodeError::Truncated)?;
    let end = start.checked_add(length).ok_or(DecodeError::Truncated)?;
    let raw = block.get(start..end).ok_or(DecodeError::Truncated)?;
    *pos = end;
    if !huffman {
        return Ok(Text::Block(start, end));
    }
    let decoded = huffman::decoded_len(raw).map_err(DecodeError::Huffman)?;
    let Some(slot) = at
        .checked_add(decoded)
        .and_then(|stop| scratch.get_mut(at..stop))
    else {
        return Ok(Text::Oversized(decoded));
    };
    let written = huffman::decode(raw, slot).map_err(DecodeError::Huffman)?;
    Ok(Text::Scratch(at, at.saturating_add(written)))
}

/// One block's decoded list so far.
#[derive(Default)]
struct Tally {
    /// A field representation has been read: no size update may follow.
    started: bool,
    fields: usize,
    list_size: usize,
    /// The first refusal; nothing is emitted after it.
    refused: Option<DecodeError>,
}

impl Tally {
    fn refuse(&mut self, error: DecodeError) {
        if self.refused.is_none() {
            self.refused = Some(error);
        }
    }

    fn deliver(
        &mut self,
        name: &[u8],
        value: &[u8],
        limits: Limits,
        emit: &mut impl FnMut(&[u8], &[u8]) -> Result<(), &'static str>,
    ) {
        self.started = true;
        if self.refused.is_some() {
            return;
        }
        self.fields = self.fields.saturating_add(1);
        self.list_size = self
            .list_size
            .saturating_add(name.len())
            .saturating_add(value.len())
            .saturating_add(ENTRY_OVERHEAD);
        if self.list_size > limits.max_list_size {
            self.refuse(DecodeError::ListTooLarge);
        } else if self.fields > limits.max_fields {
            self.refuse(DecodeError::TooManyFields);
        } else if let Err(reason) = emit(name, value) {
            self.refuse(DecodeError::Refused(reason));
        }
    }
}

/// The decoding side of one connection: its dynamic table, at most `CAP`
/// octets, and the table size its owner advertised.
#[derive(Clone, Debug)]
pub struct Decoder<const CAP: usize> {
    table: DynamicTable<CAP>,
    /// The `SETTINGS_HEADER_TABLE_SIZE` this decoder's owner sent, which
    /// bounds every size update.
    allowed: usize,
}

impl<const CAP: usize> Decoder<CAP> {
    /// A decoder whose owner advertised `allowed` as its
    /// `SETTINGS_HEADER_TABLE_SIZE`, cut to the table's limit; the table
    /// starts at that size.
    #[must_use]
    pub fn new(allowed: usize) -> Self {
        let allowed = allowed.min(DynamicTable::<CAP>::LIMIT);
        Decoder {
            table: DynamicTable::new(allowed),
            allowed,
        }
    }

    #[must_use]
    pub fn table(&self) -> &DynamicTable<CAP> {
        &self.table
    }

    /// The least scratch `decode` takes: the size this decoder allows.
    #[must_use]
    pub fn scratch_len(&self) -> usize {
        self.allowed
    }

    /// Decode one whole header block, handing each field to `emit` in
    /// order. `scratch`, at least `scratch_len` octets, holds a field's
    /// Huffman strings while they are used, so its length bounds the
    /// largest field emitted.
    ///
    /// The block is always decoded to its end unless it is malformed, so
    /// the table stays in step with the encoder: once a field passes a
    /// limit, does not fit the scratch or is refused by `emit`, no further
    /// field is emitted and that refusal is returned after the block.
    pub fn decode(
        &mut self,
        block: &[u8],
        scratch: &mut [u8],
        limits: Limits,
        emit: impl FnMut(&[u8], &[u8]) -> Result<(), &'static str>,
    ) -> Result<(), DecodeError> {
        self.decode_with_overflow(block, scratch, limits, |_, _| {}, emit)
    }

    pub(crate) fn decode_with_overflow(
        &mut self,
        block: &[u8],
        scratch: &mut [u8],
        limits: Limits,
        mut oversized: impl FnMut(&[u8], usize),
        mut emit: impl FnMut(&[u8], &[u8]) -> Result<(), &'static str>,
    ) -> Result<(), DecodeError> {
        if scratch.len() < self.allowed {
            return Err(DecodeError::Scratch);
        }
        let mut pos = 0usize;
        let mut tally = Tally::default();
        while let Some(&first) = block.get(pos) {
            let rest = block.get(pos..).unwrap_or_default();
            if first & 0x80 != 0 {
                // Indexed Header Field.
                let (index, taken) = decode_integer(rest, 7)?;
                pos += taken;
                let (name, value) = lookup(&self.table, index).ok_or(DecodeError::Index)?;
                tally.deliver(name, value, limits, &mut emit);
                continue;
            }
            if first & 0xe0 == 0x20 {
                // Dynamic Table Size Update, only before the first field.
                let (size, taken) = decode_integer(rest, 5)?;
                pos += taken;
                if tally.started || size > self.allowed {
                    return Err(DecodeError::SizeUpdate);
                }
                self.table
                    .set_max_size(size)
                    .map_err(|TooSmall| DecodeError::SizeUpdate)?;
                continue;
            }
            let (incremental, prefix) = if first & 0xc0 == 0x40 {
                (true, 6)
            } else {
                // Without indexing (0000) or never indexed (0001).
                (false, 4)
            };
            let (name_index, taken) = decode_integer(rest, prefix)?;
            pos += taken;
            let name = if name_index == 0 {
                read_string(block, &mut pos, scratch, 0)?
            } else {
                match STATIC.get(name_index - 1) {
                    Some(&(name, _)) => Text::Static(name),
                    None => {
                        let (name, _) =
                            lookup(&self.table, name_index).ok_or(DecodeError::Index)?;
                        // A dynamic name is copied out first: inserting
                        // may evict the entry it came from.
                        match scratch.get_mut(..name.len()) {
                            Some(slot) => {
                                slot.copy_from_slice(name);
                                Text::Scratch(0, name.len())
                            }
                            None => Text::Oversized(name.len()),
                        }
                    }
                }
            };
            let at = match name {
                Text::Scratch(_, end) => end,
                _ => 0,
            };
            let value = read_string(block, &mut pos, scratch, at)?;
            if text_len(name).saturating_add(text_len(value)) > scratch.len() {
                // Name and value together exceed the scratch, Huffman-coded
                // or not, and the scratch is at least the table's maximum
                // size: as an entry the field would empty the table.
                if incremental {
                    self.table.clear();
                }
                tally.started = true;
                if tally.refused.is_none() {
                    oversized(resolve(name, block, scratch), text_len(value));
                }
                tally.refuse(DecodeError::FieldTooLarge);
                continue;
            }
            let (name, value) = (
                resolve(name, block, scratch),
                resolve(value, block, scratch),
            );
            if incremental {
                self.table.add(name, value);
            }
            tally.deliver(name, value, limits, &mut emit);
        }
        match tally.refused {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

/// One field to encode. A sensitive field is sent never indexed (RFC
/// 7541, "Never-Indexed Literals") and never enters the dynamic table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Field<'a> {
    pub name: &'a [u8],
    pub value: &'a [u8],
    pub sensitive: bool,
}

/// The encoding side of one connection: its dynamic table, at most `CAP`
/// octets and never more than the peer's `SETTINGS_HEADER_TABLE_SIZE`.
#[derive(Clone, Debug)]
pub struct Encoder<const CAP: usize> {
    table: DynamicTable<CAP>,
    /// The smallest size since the last block, when it differs.
    smallest: Option<usize>,
    huffman: bool,
}

impl<const CAP: usize> Default for Encoder<CAP> {
    fn default() -> Self {
        Self::new(true)
    }
}

/// The most octets the pending size updates of one block take: two
/// updates of at most four octets each.
pub const UPDATES_BOUND: usize = 8;

impl<const CAP: usize> Encoder<CAP> {
    /// An encoder whose peer's decoder starts at `DEFAULT_TABLE_SIZE`.
    /// `huffman` Huffman-codes each string the code does not lengthen.
    #[must_use]
    pub fn new(huffman: bool) -> Self {
        Self::starting_at(DEFAULT_TABLE_SIZE, huffman)
    }

    /// An encoder whose peer's decoder holds its table at `size` before
    /// the first block; a table limit below that is signalled at the
    /// first block.
    #[must_use]
    pub fn starting_at(size: usize, huffman: bool) -> Self {
        let limit = DynamicTable::<CAP>::LIMIT.min(size);
        Encoder {
            table: DynamicTable::new(limit),
            smallest: (limit != size).then_some(limit),
            huffman,
        }
    }

    #[must_use]
    pub fn table(&self) -> &DynamicTable<CAP> {
        &self.table
    }

    /// The peer's `SETTINGS_HEADER_TABLE_SIZE`: the table is held to it,
    /// cut to the table's limit, and the change signalled at the next
    /// block.
    pub fn set_peer_table_size(&mut self, size: u32) {
        let size = usize::try_from(size)
            .unwrap_or(usize::MAX)
            .min(DynamicTable::<CAP>::LIMIT);
        if size == self.table.max_size() && self.smallest.is_none() {
            return;
        }
        // Shrinking evicts now: no later field of this table may refer to
        // an entry the peer's decoder will have evicted.
        let _ = self.table.set_max_size(size);
        self.smallest = Some(self.smallest.map_or(size, |least| least.min(size)));
    }

    /// The most octets one field can take: its two lengths' integers,
    /// its index or literal name, and its value, never Huffman-lengthened.
    #[must_use]
    pub fn field_bound(field: &Field<'_>) -> usize {
        12usize
            .saturating_add(field.name.len())
            .saturating_add(field.value.len())
    }

    /// The most octets a block of `groups`' fields, in order, can take.
    #[must_use]
    pub fn block_bound(groups: &[&[Field<'_>]]) -> usize {
        groups
            .iter()
            .flat_map(|group| group.iter())
            .fold(UPDATES_BOUND, |sum, field| {
                sum.saturating_add(Self::field_bound(field))
            })
    }

    /// Encode one header block of `groups`' fields, in order, into `out`,
    /// returning the octets written. `out` must hold `block_bound(groups)`;
    /// otherwise nothing changes and `TooSmall` is returned, so a refused
    /// block leaves the table in step with the peer's.
    pub fn encode(&mut self, groups: &[&[Field<'_>]], out: &mut [u8]) -> Result<usize, TooSmall> {
        if out.len() < Self::block_bound(groups) {
            return Err(TooSmall);
        }
        let fields = groups.iter().flat_map(|group| group.iter());
        let mut written = 0usize;
        if let Some(smallest) = self.smallest.take() {
            let current = self.table.max_size();
            if smallest < current {
                written +=
                    encode_integer(out.get_mut(written..).ok_or(TooSmall)?, smallest, 5, 0x20)?;
            }
            written += encode_integer(out.get_mut(written..).ok_or(TooSmall)?, current, 5, 0x20)?;
        }
        for field in fields {
            let slot = out.get_mut(written..).ok_or(TooSmall)?;
            written += self.field(field, slot)?;
        }
        Ok(written)
    }

    fn exact(&self, field: &Field<'_>) -> Option<usize> {
        if let Some(place) = STATIC
            .iter()
            .position(|&(name, value)| name == field.name && value == field.value)
        {
            return Some(place + 1);
        }
        self.table
            .entries()
            .find(|&(_, name, value)| name == field.name && value == field.value)
            .map(|(index, _, _)| table::STATIC_LEN + index)
    }

    fn name_index(&self, name: &[u8]) -> Option<usize> {
        if let Some(place) = STATIC.iter().position(|&(known, _)| known == name) {
            return Some(place + 1);
        }
        self.table
            .entries()
            .find(|&(_, known, _)| known == name)
            .map(|(index, _, _)| table::STATIC_LEN + index)
    }

    fn field(&mut self, field: &Field<'_>, out: &mut [u8]) -> Result<usize, TooSmall> {
        if !field.sensitive {
            if let Some(index) = self.exact(field) {
                return encode_integer(out, index, 7, 0x80);
            }
        }
        let size = ENTRY_OVERHEAD
            .saturating_add(field.name.len())
            .saturating_add(field.value.len());
        let incremental = !field.sensitive && size <= self.table.max_size();
        let (prefix, flags) = if field.sensitive {
            (4, 0x10)
        } else if incremental {
            (6, 0x40)
        } else {
            (4, 0x00)
        };
        let mut written = match self.name_index(field.name) {
            Some(index) => encode_integer(out, index, prefix, flags)?,
            None => {
                let first = encode_integer(out, 0, prefix, flags)?;
                first + self.string(field.name, out.get_mut(first..).ok_or(TooSmall)?)?
            }
        };
        written += self.string(field.value, out.get_mut(written..).ok_or(TooSmall)?)?;
        if incremental {
            self.table.add(field.name, field.value);
        }
        Ok(written)
    }

    fn string(&self, text: &[u8], out: &mut [u8]) -> Result<usize, TooSmall> {
        let coded = huffman::encoded_len(text);
        if self.huffman && coded <= text.len() {
            let head = encode_integer(out, coded, 7, 0x80)?;
            let body = huffman::encode(text, out.get_mut(head..).ok_or(TooSmall)?)?;
            return Ok(head + body);
        }
        let head = encode_integer(out, text.len(), 7, 0)?;
        let end = head.checked_add(text.len()).ok_or(TooSmall)?;
        out.get_mut(head..end)
            .ok_or(TooSmall)?
            .copy_from_slice(text);
        Ok(end)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text
            .bytes()
            .filter(u8::is_ascii_hexdigit)
            .map(|d| match d {
                b'0'..=b'9' => d - b'0',
                b'a'..=b'f' => d - b'a' + 10,
                _ => d - b'A' + 10,
            })
            .collect();
        digits.chunks(2).map(|p| p[0] << 4 | p[1]).collect()
    }

    const NO_LIMITS: Limits = Limits {
        max_list_size: usize::MAX,
        max_fields: usize::MAX,
    };

    fn decode_all<const CAP: usize>(
        decoder: &mut Decoder<CAP>,
        block: &[u8],
    ) -> Result<Vec<(String, String)>, DecodeError> {
        let mut scratch = vec![0u8; decoder.scratch_len().max(8192)];
        let mut list = Vec::new();
        decoder.decode(block, &mut scratch, NO_LIMITS, |name, value| {
            list.push((
                String::from_utf8(name.to_vec()).unwrap(),
                String::from_utf8(value.to_vec()).unwrap(),
            ));
            Ok(())
        })?;
        Ok(list)
    }

    fn fields<'a>(list: &'a [(&'a str, &'a str)]) -> Vec<Field<'a>> {
        list.iter()
            .map(|(name, value)| Field {
                name: name.as_bytes(),
                value: value.as_bytes(),
                sensitive: false,
            })
            .collect()
    }

    fn encode_all<const CAP: usize>(encoder: &mut Encoder<CAP>, list: &[(&str, &str)]) -> Vec<u8> {
        let list = fields(list);
        // Split in two groups, as a connection's pseudo-header fields and
        // the rest are.
        let (first, second) = list.split_at(list.len() / 2);
        let groups: [&[Field<'_>]; 2] = [first, second];
        let mut out = vec![0u8; Encoder::<CAP>::block_bound(&groups)];
        let n = encoder.encode(&groups, &mut out).unwrap();
        out.truncate(n);
        out
    }

    fn owned(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(n, v)| ((*n).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn rfc_integer_examples() {
        // RFC 7541, "Integer Representation Examples".
        let mut out = [0u8; 8];
        assert_eq!(encode_integer(&mut out, 10, 5, 0), Ok(1));
        assert_eq!(out[0], 0x0a);
        assert_eq!(encode_integer(&mut out, 1337, 5, 0), Ok(3));
        assert_eq!(&out[..3], &[0x1f, 0x9a, 0x0a]);
        assert_eq!(encode_integer(&mut out, 42, 8, 0), Ok(1));
        assert_eq!(out[0], 42);
        assert_eq!(decode_integer(&[0x0a], 5), Ok((10, 1)));
        assert_eq!(decode_integer(&[0x1f, 0x9a, 0x0a], 5), Ok((1337, 3)));
        assert_eq!(decode_integer(&[0x2a], 8), Ok((42, 1)));
        // The prefix's flag bits are not the value's.
        assert_eq!(decode_integer(&[0xea], 5), Ok((10, 1)));
        // Exactly the prefix's maximum takes a zero continuation.
        assert_eq!(encode_integer(&mut out, 31, 5, 0), Ok(2));
        assert_eq!(&out[..2], &[0x1f, 0x00]);
        assert_eq!(encode_integer(&mut out[..2], 1337, 5, 0), Err(TooSmall));
    }

    #[test]
    fn integers_are_bounded() {
        // Four continuation octets are the most taken.
        assert_eq!(
            decode_integer(&[0x1f, 0xff, 0xff, 0xff, 0x7f], 5),
            Ok((31 + 0x0fff_ffff, 5))
        );
        assert_eq!(
            decode_integer(&[0x1f, 0xff, 0xff, 0xff, 0xff, 0x00], 5),
            Err(DecodeError::Integer)
        );
        assert_eq!(
            decode_integer(&[0x1f, 0x80, 0x80, 0x80, 0x80], 5),
            Err(DecodeError::Integer)
        );
        assert_eq!(
            decode_integer(&[0x1f, 0xff], 5),
            Err(DecodeError::Truncated)
        );
        assert_eq!(decode_integer(&[], 5), Err(DecodeError::Truncated));
    }

    #[test]
    fn rfc_field_representation_examples() {
        // RFC 7541, "Header Field Representation Examples".
        let mut decoder = Decoder::<4096>::new(4096);
        let block = hex("400a 6375 7374 6f6d 2d6b 6579 0d63 7573 746f 6d2d 6865 6164 6572");
        assert_eq!(
            decode_all(&mut decoder, &block),
            Ok(owned(&[("custom-key", "custom-header")]))
        );
        assert_eq!(decoder.table().size(), 55);
        let mut encoder = Encoder::<4096>::new(false);
        assert_eq!(
            encode_all(&mut encoder, &[("custom-key", "custom-header")]),
            block
        );

        let mut decoder = Decoder::<4096>::new(4096);
        let block = hex("040c 2f73 616d 706c 652f 7061 7468");
        assert_eq!(
            decode_all(&mut decoder, &block),
            Ok(owned(&[(":path", "/sample/path")]))
        );
        assert!(decoder.table().is_empty());

        let mut decoder = Decoder::<4096>::new(4096);
        let block = hex("1008 7061 7373 776f 7264 0673 6563 7265 74");
        assert_eq!(
            decode_all(&mut decoder, &block),
            Ok(owned(&[("password", "secret")]))
        );
        assert!(decoder.table().is_empty());
        let mut encoder = Encoder::<4096>::new(false);
        let sensitive = Field {
            name: b"password",
            value: b"secret",
            sensitive: true,
        };
        let mut out = [0u8; 64];
        let n = encoder.encode(&[&[sensitive]], &mut out).unwrap();
        assert_eq!(&out[..n], &block[..]);
        assert!(encoder.table().is_empty());

        let mut decoder = Decoder::<4096>::new(4096);
        assert_eq!(
            decode_all(&mut decoder, &[0x82]),
            Ok(owned(&[(":method", "GET")]))
        );
        assert!(decoder.table().is_empty());
    }

    const REQUESTS: [&[(&str, &str)]; 3] = [
        &[
            (":method", "GET"),
            (":scheme", "http"),
            (":path", "/"),
            (":authority", "www.example.com"),
        ],
        &[
            (":method", "GET"),
            (":scheme", "http"),
            (":path", "/"),
            (":authority", "www.example.com"),
            ("cache-control", "no-cache"),
        ],
        &[
            (":method", "GET"),
            (":scheme", "https"),
            (":path", "/index.html"),
            (":authority", "www.example.com"),
            ("custom-key", "custom-value"),
        ],
    ];

    const RESPONSES: [&[(&str, &str)]; 3] = [
        &[
            (":status", "302"),
            ("cache-control", "private"),
            ("date", "Mon, 21 Oct 2013 20:13:21 GMT"),
            ("location", "https://www.example.com"),
        ],
        &[
            (":status", "307"),
            ("cache-control", "private"),
            ("date", "Mon, 21 Oct 2013 20:13:21 GMT"),
            ("location", "https://www.example.com"),
        ],
        &[
            (":status", "200"),
            ("cache-control", "private"),
            ("date", "Mon, 21 Oct 2013 20:13:22 GMT"),
            ("location", "https://www.example.com"),
            ("content-encoding", "gzip"),
            (
                "set-cookie",
                "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1",
            ),
        ],
    ];

    /// Encode and decode a sequence of lists on one connection, each block as
    /// the RFC prints it, each table at the size it prints.
    fn rfc_sequence(
        table_size: usize,
        huffman: bool,
        lists: &[&[(&str, &str)]; 3],
        blocks: [&str; 3],
        sizes: [usize; 3],
    ) {
        let mut decoder = Decoder::<4096>::new(table_size);
        let mut encoder = Encoder::<4096>::starting_at(table_size, huffman);
        for ((list, block), size) in lists.iter().zip(blocks).zip(sizes) {
            let block = hex(block);
            assert_eq!(encode_all(&mut encoder, list), block);
            assert_eq!(decode_all(&mut decoder, &block), Ok(owned(list)));
            assert_eq!(decoder.table().size(), size);
            assert_eq!(encoder.table().size(), size);
        }
    }

    #[test]
    fn rfc_request_examples_without_huffman() {
        rfc_sequence(
            4096,
            false,
            &REQUESTS,
            [
                "8286 8441 0f77 7777 2e65 7861 6d70 6c65 2e63 6f6d",
                "8286 84be 5808 6e6f 2d63 6163 6865",
                "8287 85bf 400a 6375 7374 6f6d 2d6b 6579 0c63 7573 746f 6d2d 7661 6c75 65",
            ],
            [57, 110, 164],
        );
    }

    #[test]
    fn rfc_request_examples_with_huffman() {
        rfc_sequence(
            4096,
            true,
            &REQUESTS,
            [
                "8286 8441 8cf1 e3c2 e5f2 3a6b a0ab 90f4 ff",
                "8286 84be 5886 a8eb 1064 9cbf",
                "8287 85bf 4088 25a8 49e9 5ba9 7d7f 8925 a849 e95b b8e8 b4bf",
            ],
            [57, 110, 164],
        );
    }

    #[test]
    fn rfc_response_examples_without_huffman() {
        rfc_sequence(
            256,
            false,
            &RESPONSES,
            [
                "4803 3330 3258 0770 7269 7661 7465 611d 4d6f 6e2c 2032 3120 4f63 7420 3230 3133
             2032 303a 3133 3a32 3120 474d 546e 1768 7474 7073 3a2f 2f77 7777 2e65 7861 6d70
             6c65 2e63 6f6d",
                "4803 3330 37c1 c0bf",
                "88c1 611d 4d6f 6e2c 2032 3120 4f63 7420 3230 3133 2032 303a 3133 3a32 3220 474d
             54c0 5a04 677a 6970 7738 666f 6f3d 4153 444a 4b48 514b 425a 584f 5157 454f 5049
             5541 5851 5745 4f49 553b 206d 6178 2d61 6765 3d33 3630 303b 2076 6572 7369 6f6e
             3d31",
            ],
            [222, 222, 215],
        );
    }

    #[test]
    fn rfc_response_examples_with_huffman() {
        rfc_sequence(
            256,
            true,
            &RESPONSES,
            [
                "4882 6402 5885 aec3 771a 4b61 96d0 7abe 9410 54d4 44a8 2005 9504 0b81 66e0 82a6
             2d1b ff6e 919d 29ad 1718 63c7 8f0b 97c8 e9ae 82ae 43d3",
                "4883 640e ffc1 c0bf",
                "88c1 6196 d07a be94 1054 d444 a820 0595 040b 8166 e084 a62d 1bff c05a 839b d9ab
             77ad 94e7 821d d7f2 e6c7 b335 dfdf cd5b 3960 d5af 2708 7f36 72c1 ab27 0fb5 291f
             9587 3160 65c0 03ed 4ee5 b106 3d50 07",
            ],
            [222, 222, 215],
        );
    }

    #[test]
    fn malformed_blocks_are_compression_errors() {
        let cases: &[(&str, DecodeError)] = &[
            // A literal whose name runs past the block.
            ("400a 6375", DecodeError::Truncated),
            // A literal with no value.
            ("4003 6162 63", DecodeError::Truncated),
            // Index 0, and one past both tables.
            ("80", DecodeError::Index),
            ("be", DecodeError::Index),
            ("7e01 61", DecodeError::Index),
            // An integer with too many continuation octets.
            ("ffff ffff ff7f", DecodeError::Integer),
            // A size update after a field.
            ("8220", DecodeError::SizeUpdate),
            // A size update past what was advertised: 4097.
            ("3fe2 1f", DecodeError::SizeUpdate),
            // Huffman: a whole octet of padding, and EOS.
            ("0081 ff00", DecodeError::Huffman(HuffmanError::Padding)),
            ("0084 ffff ffff 00", DecodeError::Huffman(HuffmanError::Eos)),
            (
                "0001 6184 ffff ffff",
                DecodeError::Huffman(HuffmanError::Eos),
            ),
        ];
        for &(block, error) in cases {
            let mut decoder = Decoder::<8192>::new(4096);
            assert_eq!(decode_all(&mut decoder, &hex(block)), Err(error), "{block}");
            assert!(error.is_compression_error());
        }
        // A size update at the start, and two of them, are fine.
        let mut decoder = Decoder::<4096>::new(4096);
        assert_eq!(
            decode_all(&mut decoder, &hex("203f e11f 82")),
            Ok(owned(&[(":method", "GET")]))
        );
        assert_eq!(decoder.table().max_size(), 4096);
        // The scratch must hold the table's size.
        let mut decoder = Decoder::<4096>::new(4096);
        let mut scratch = [0u8; 100];
        assert_eq!(
            decoder.decode(&[0x82], &mut scratch, NO_LIMITS, |_, _| Ok(())),
            Err(DecodeError::Scratch)
        );
    }

    #[test]
    fn a_refused_list_is_decoded_to_its_end_and_the_table_kept_in_step() {
        // Three literal fields with incremental indexing.
        let mut encoder = Encoder::<4096>::new(false);
        let list = [("a", "1"), ("b", "2"), ("c", "3")];
        let block = encode_all(&mut encoder, &list);
        let cases = [
            (
                Limits {
                    max_list_size: 2 * 34,
                    max_fields: 10,
                },
                DecodeError::ListTooLarge,
            ),
            (
                Limits {
                    max_list_size: usize::MAX,
                    max_fields: 2,
                },
                DecodeError::TooManyFields,
            ),
        ];
        for (limits, error) in cases {
            let mut decoder = Decoder::<4096>::new(4096);
            let mut scratch = vec![0u8; 4096];
            let mut seen = Vec::new();
            let result = decoder.decode(&block, &mut scratch, limits, |name, _| {
                seen.push(name.to_vec());
                Ok(())
            });
            assert_eq!(result, Err(error));
            assert!(!error.is_compression_error());
            assert_eq!(seen, vec![b"a".to_vec(), b"b".to_vec()]);
            assert_eq!(decoder.table().len(), 3);
        }
        let mut decoder = Decoder::<4096>::new(4096);
        let mut scratch = vec![0u8; 4096];
        let mut seen = 0;
        let result = decoder.decode(&block, &mut scratch, NO_LIMITS, |_, _| {
            seen += 1;
            Err("no")
        });
        assert_eq!(result, Err(DecodeError::Refused("no")));
        assert_eq!(seen, 1);
        assert_eq!(decoder.table().len(), 3);
    }

    #[test]
    fn a_field_larger_than_the_scratch_empties_the_table_as_its_entry_would() {
        let mut decoder = Decoder::<64>::new(64);
        let mut encoder = Encoder::<64>::starting_at(64, true);
        let first = encode_all(&mut encoder, &[("k", "v")]);
        assert_eq!(decode_all(&mut decoder, &first), Ok(owned(&[("k", "v")])));
        assert_eq!(decoder.table().len(), 1);
        // A Huffman value of 80 octets, literal with incremental indexing.
        let long = "0".repeat(80);
        let mut block = vec![0x40, 0x01, b'x'];
        let mut coded = vec![0u8; huffman::encoded_len(long.as_bytes())];
        huffman::encode(long.as_bytes(), &mut coded).unwrap();
        block.push(0x80 | coded.len() as u8);
        block.extend_from_slice(&coded);
        // And an indexed field after it.
        block.push(0x82);
        let mut scratch = [0u8; 64];
        let mut seen = 0;
        let result = decoder.decode(&block, &mut scratch, NO_LIMITS, |_, _| {
            seen += 1;
            Ok(())
        });
        assert_eq!(result, Err(DecodeError::FieldTooLarge));
        assert_eq!(seen, 0);
        assert!(decoder.table().is_empty());
    }

    #[test]
    fn a_plain_literal_larger_than_the_scratch_is_refused_the_same_way() {
        let mut decoder = Decoder::<64>::new(64);
        let mut encoder = Encoder::<64>::starting_at(64, false);
        let first = encode_all(&mut encoder, &[("k", "v")]);
        assert_eq!(decode_all(&mut decoder, &first), Ok(owned(&[("k", "v")])));
        // A raw value of 64 octets under a one-octet name: 65 > 64.
        let mut block = vec![0x40, 0x01, b'x', 64];
        block.extend_from_slice(&[b'0'; 64]);
        block.push(0x82);
        let mut scratch = [0u8; 64];
        let mut seen = 0;
        let result = decoder.decode(&block, &mut scratch, NO_LIMITS, |_, _| {
            seen += 1;
            Ok(())
        });
        assert_eq!(result, Err(DecodeError::FieldTooLarge));
        assert_eq!(seen, 0);
        assert!(decoder.table().is_empty());
        // Exactly the scratch is taken.
        let mut decoder = Decoder::<64>::new(64);
        let mut block = vec![0x00, 0x01, b'x', 63];
        block.extend_from_slice(&[b'0'; 63]);
        assert_eq!(
            decoder.decode(&block, &mut scratch, NO_LIMITS, |_, _| Ok(())),
            Ok(())
        );
    }

    #[test]
    fn an_indexed_name_from_the_entry_it_evicts_is_kept() {
        // Table of 64: "name: v" is 32 + 5 = 37; a second value under the
        // same, dynamic name evicts the entry the name came from.
        let mut decoder = Decoder::<64>::new(64);
        let mut encoder = Encoder::<64>::starting_at(64, false);
        let blocks = [
            encode_all(&mut encoder, &[("name", "v")]),
            encode_all(&mut encoder, &[("name", "w")]),
        ];
        // The second block names entry 62, the dynamic "name".
        assert_eq!(blocks[1][0], 0x7e);
        assert_eq!(
            decode_all(&mut decoder, &blocks[0]),
            Ok(owned(&[("name", "v")]))
        );
        assert_eq!(
            decode_all(&mut decoder, &blocks[1]),
            Ok(owned(&[("name", "w")]))
        );
        assert_eq!(decoder.table().len(), 1);
        assert_eq!(decoder.table().get(1), Some((&b"name"[..], &b"w"[..])));
    }

    #[test]
    fn the_encoder_signals_table_size_changes_and_refuses_a_short_buffer() {
        let mut encoder = Encoder::<4096>::new(false);
        encoder.set_peer_table_size(0);
        encoder.set_peer_table_size(100);
        let block = encode_all(&mut encoder, &[(":method", "GET")]);
        // The least size, then the final one, before the first field.
        assert_eq!(block, vec![0x20, 0x3f, 0x45, 0x82]);
        let mut decoder = Decoder::<4096>::new(4096);
        assert_eq!(
            decode_all(&mut decoder, &block),
            Ok(owned(&[(":method", "GET")]))
        );
        assert_eq!(decoder.table().max_size(), 100);
        // Nothing is pending once signalled.
        assert_eq!(encode_all(&mut encoder, &[(":method", "GET")]), vec![0x82]);
        // A table below the peer's default is signalled at the first block.
        let mut small = Encoder::<256>::new(false);
        assert_eq!(
            encode_all(&mut small, &[(":method", "GET")]),
            vec![0x3f, 0xe1, 0x01, 0x82]
        );
        // A peer table larger than ours changes nothing.
        small.set_peer_table_size(65_536);
        assert_eq!(encode_all(&mut small, &[(":method", "GET")]), vec![0x82]);
        // A short buffer is refused before the table changes.
        let mut encoder = Encoder::<4096>::new(false);
        let list = [("custom", "value")];
        let list = fields(&list);
        let mut out = vec![0u8; Encoder::<4096>::block_bound(&[&list]) - 1];
        assert_eq!(encoder.encode(&[&list], &mut out), Err(TooSmall));
        assert!(encoder.table().is_empty());
    }

    #[test]
    fn an_entry_larger_than_the_table_is_sent_without_indexing() {
        let mut encoder = Encoder::<64>::starting_at(64, false);
        let value = "v".repeat(40);
        let block = encode_all(&mut encoder, &[("custom", &value)]);
        assert_eq!(block[0], 0x00);
        assert!(encoder.table().is_empty());
        let mut decoder = Decoder::<64>::new(64);
        assert_eq!(
            decode_all(&mut decoder, &block),
            Ok(owned(&[("custom", &value)]))
        );
    }

    #[test]
    fn encoder_and_decoder_stay_in_step_over_many_blocks() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let names = ["a", "accept", "x-long-name", ":path", "cookie", "date"];
        for (table, huffman) in [(0usize, false), (64, true), (256, false), (4096, true)] {
            let mut encoder = Encoder::<4096>::starting_at(table, huffman);
            let mut decoder = Decoder::<4096>::new(table);
            for round in 0..200 {
                if round % 50 == 49 {
                    let size = (next() % 300) as u32;
                    encoder.set_peer_table_size(size.min(table as u32));
                }
                let count = (next() % 6) as usize;
                let mut owned_list = Vec::new();
                for _ in 0..count {
                    let name = names[(next() % names.len() as u64) as usize];
                    let length = (next() % 40) as usize;
                    let value: String = (0..length)
                        .map(|_| char::from(b' ' + (next() % 95) as u8))
                        .collect();
                    owned_list.push((name.to_string(), value));
                }
                let list: Vec<(&str, &str)> = owned_list
                    .iter()
                    .map(|(n, v)| (n.as_str(), v.as_str()))
                    .collect();
                let block = encode_all(&mut encoder, &list);
                assert_eq!(decode_all(&mut decoder, &block), Ok(owned_list.clone()));
                let ours: Vec<_> = encoder.table().entries().collect();
                let theirs: Vec<_> = decoder.table().entries().collect();
                assert_eq!(ours, theirs);
            }
        }
    }
}
