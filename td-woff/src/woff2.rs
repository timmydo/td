//! WOFF 2.0 single-font containers. See DESIGN.md.
use super::{
    put, sniff, u16_at, u32_at, usize_at, Container, Error, APPLE_TRUE, MAX_SFNT_BYTES, MAX_TABLES,
    OTTO, RECORD, SFNT_HEADER, TRUETYPE,
};
use Error::{Limit, Malformed as Bad, Storage, Truncated};

mod glyph;
pub use td_brotli::SCRATCH_WORDS as WOFF2_SCRATCH;
type Checked<T> = Result<T, Error>;

const HEADER: usize = 48;
const TAGS: &[&[u8; 4]] = &[
    b"cmap", b"head", b"hhea", b"hmtx", b"maxp", b"name", b"OS/2", b"post", b"cvt ", b"fpgm",
    b"glyf", b"loca", b"prep", b"CFF ", b"VORG", b"EBDT", b"EBLC", b"gasp", b"hdmx", b"kern",
    b"LTSH", b"PCLT", b"VDMX", b"vhea", b"vmtx", b"BASE", b"GDEF", b"GPOS", b"GSUB", b"EBSC",
    b"JSTF", b"MATH", b"CBDT", b"CBLC", b"COLR", b"CPAL", b"SVG ", b"sbix", b"acnt", b"avar",
    b"bdat", b"bloc", b"bsln", b"cvar", b"fdsc", b"feat", b"fmtx", b"fvar", b"gvar", b"hsty",
    b"just", b"lcar", b"mort", b"morx", b"opbd", b"prop", b"trak", b"Zapf", b"Silf", b"Glat",
    b"Gloc", b"Feat", b"Sill",
];

#[derive(Clone, Copy)]
struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Checked<&'a [u8]> {
        let (s, tail) = self.0.split_at_checked(n).ok_or(Truncated("WOFF2 field"))?;
        self.0 = tail;
        Ok(s)
    }
    fn byte(&mut self) -> Checked<u8> {
        self.take(1)?.first().copied().ok_or(Truncated("byte"))
    }
    fn word(&mut self) -> Checked<u16> {
        u16_at(self.take(2)?, 0, "word")
    }
    fn base128(&mut self) -> Checked<usize> {
        let mut v = 0u32;
        for i in 0..5 {
            let b = self.byte()?;
            if i == 0 && b == 128 || v > u32::MAX >> 7 {
                return Err(Bad("UIntBase128"));
            }
            v = (v << 7) | u32::from(b & 127);
            if b < 128 {
                return Ok(v as usize);
            }
        }
        Err(Bad("UIntBase128"))
    }
    fn short(&mut self) -> Checked<u16> {
        match self.byte()? {
            253 => self.word(),
            254 => Ok(506 + u16::from(self.byte()?)),
            255 => Ok(253 + u16::from(self.byte()?)),
            n => Ok(n as u16),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Entry {
    tag: [u8; 4],
    transformed: bool,
    input: usize,
    stored: usize,
    offset: usize,
    len: usize,
}
impl Entry {
    fn data<'a>(&self, stream: &'a [u8]) -> Checked<&'a [u8]> {
        stream
            .get(self.input..self.input + self.stored)
            .ok_or(Truncated("font stream"))
    }
    fn output<'a>(&self, out: &'a [u8]) -> Checked<&'a [u8]> {
        out.get(self.offset..self.offset + self.len).ok_or(Storage)
    }
}
#[derive(Clone, Copy)]
struct Directory {
    entries: [Entry; MAX_TABLES],
    count: usize,
    flavor: u32,
}
impl Directory {
    fn all(&self) -> Checked<&[Entry]> {
        self.entries.get(..self.count).ok_or(Bad("table count"))
    }
    fn get(&self, tag: &[u8; 4]) -> Checked<&Entry> {
        self.all()?
            .iter()
            .find(|e| e.tag == *tag)
            .ok_or(Bad("missing companion table"))
    }
    fn transformed(&self, tag: &[u8; 4]) -> bool {
        self.get(tag).is_ok_and(|e| e.transformed)
    }
}

pub struct Woff2<'a> {
    dir: Directory,
    compressed: &'a [u8],
    size: usize,
}
impl<'a> Woff2<'a> {
    pub fn read(bytes: &'a [u8]) -> Checked<Self> {
        if sniff(bytes) != Container::Woff2 {
            return Err(Bad("signature"));
        }
        let flavor = u32_at(bytes, 4, "flavor")?;
        if !matches!(flavor, TRUETYPE | APPLE_TRUE | OTTO) {
            return Err(Bad("flavor"));
        }
        if usize_at(bytes, 8, "file length")? != bytes.len() {
            return Err(Bad("file length"));
        }
        let count = usize::from(u16_at(bytes, 12, "table count")?);
        if count == 0 {
            return Err(Bad("table count"));
        }
        if count > MAX_TABLES {
            return Err(Limit("table count"));
        }
        let mut dir = Directory {
            entries: [Entry::default(); MAX_TABLES],
            count,
            flavor,
        };
        let mut reader = Reader(bytes.get(HEADER..).ok_or(Truncated("WOFF2 header"))?);
        let mut size = 0usize;
        let entries = dir.entries.get_mut(..count).ok_or(Bad("directory"))?;
        let mut glyf = false;
        for entry in entries.iter_mut() {
            let flags = reader.byte()?;
            let tag = match TAGS.get(usize::from(flags & 63)) {
                Some(tag) => **tag,
                None => reader
                    .take(4)?
                    .try_into()
                    .map_err(|_| Truncated("custom tag"))?,
            };
            if tag == *b"glyf" {
                glyf = true;
            }
            if tag == *b"loca" && !glyf {
                return Err(Bad("loca order"));
            }
            let transformed = match (&tag, flags >> 6) {
                (b"glyf" | b"loca", 0) | (b"hmtx", 1) => true,
                (b"glyf" | b"loca", 3) | (_, 0) => false,
                _ => return Err(Bad("transform version")),
            };
            let len = reader.base128()?;
            let stored = if transformed { reader.base128()? } else { len };
            if transformed && tag == *b"loca" && stored != 0 {
                return Err(Bad("loca stream"));
            }
            *entry = Entry {
                tag,
                transformed,
                input: size,
                stored,
                len,
                offset: 0,
            };
            size = size
                .checked_add(stored)
                .filter(|&s| s <= MAX_SFNT_BYTES)
                .ok_or(Limit("font stream"))?;
        }
        entries.sort_unstable_by_key(|e| e.tag);
        if entries
            .windows(2)
            .any(|pair| matches!(pair,[a,b] if a.tag==b.tag))
        {
            return Err(Bad("duplicate table"));
        }
        if dir.transformed(b"glyf") != dir.transformed(b"loca") {
            return Err(Bad("glyf and loca transforms"));
        }
        let compressed = reader.take(usize_at(bytes, 20, "compressed length")?)?;
        if compressed.is_empty() {
            return Err(Bad("empty font stream"));
        }
        // §3.2 inserts totalCompressedSize before the version fields.
        for at in [28, 40] {
            let start = usize_at(bytes, at, "optional block offset")?;
            let n = usize_at(bytes, at + 4, "optional block length")?;
            if at == 28 && (start == 0) != (usize_at(bytes, 36, "metadata size")? == 0) {
                return Err(Bad("metadata size"));
            }
            if start == 0 && n == 0 {
                continue;
            }
            if start == 0 || n == 0 {
                return Err(Bad("optional block"));
            }
            let pos = bytes.len() - reader.0.len();
            let pad = pos.next_multiple_of(4) - pos;
            if start != pos + pad || reader.take(pad)?.iter().any(|&b| b != 0) {
                return Err(Bad("optional block alignment"));
            }
            reader.take(n)?;
            if at == 40 && !reader.0.is_empty() {
                return Err(Bad("trailing private data"));
            }
        }
        let end = bytes.len() - reader.0.len();
        if !reader.0.is_empty()
            && (bytes.len() != end.next_multiple_of(4) || reader.0.iter().any(|&b| b != 0))
        {
            return Err(Bad("trailing bytes"));
        }
        Ok(Self {
            dir,
            compressed,
            size,
        })
    }
    pub fn flavor(&self) -> Container {
        if self.dir.flavor == OTTO {
            Container::Cff
        } else {
            Container::TrueType
        }
    }
    pub fn stream_len(&self) -> usize {
        self.size
    }

    /// Decompress the transformed tables and measure the reconstructed
    /// sfnt. The caller can release scratch before allocating the latter.
    pub fn unpack<'b>(
        &self,
        buf: &'b mut [u8],
        scratch: &mut [u16],
        work: usize,
    ) -> Checked<Tables<'b>> {
        if buf.len() != self.size {
            return Err(Storage);
        }
        let n = td_brotli::decode(self.compressed, buf, scratch, work).map_err(|e| match e {
            td_brotli::Error::Work => Limit("Brotli work"),
            td_brotli::Error::Scratch => Storage,
            td_brotli::Error::Truncated => Truncated("Brotli stream"),
            _ => Bad("Brotli stream"),
        })?;
        if n != buf.len() {
            return Err(Bad("font stream length"));
        }
        let mut dir = self.dir;
        let mut glyph_len = None;
        if dir.transformed(b"glyf") || dir.transformed(b"hmtx") {
            let shape = Shape::read(&dir, buf)?;
            if dir.transformed(b"glyf") {
                glyph_len = Some(glyph::rebuild(dir.get(b"glyf")?.data(buf)?, shape, None)?);
            }
        }
        let mut size = SFNT_HEADER + RECORD * dir.count;
        // hmtx can read either reconstructed or verbatim glyf and loca.
        let entries = dir.entries.get_mut(..dir.count).ok_or(Bad("directory"))?;
        for last in [false, true] {
            for entry in entries.iter_mut().filter(|e| (e.tag == *b"hmtx") == last) {
                if entry.tag == *b"glyf" {
                    if let Some(n) = glyph_len {
                        entry.len = n;
                    }
                }
                entry.offset = size;
                size = size
                    .checked_add(entry.len)
                    .filter(|&n| n <= MAX_SFNT_BYTES)
                    .ok_or(Limit("sfnt size"))?
                    .next_multiple_of(4);
            }
        }
        Ok(Tables {
            dir,
            stream: buf,
            size,
        })
    }
}

#[derive(Clone, Copy)]
struct Shape {
    count: usize,
    long: bool,
}
impl Shape {
    fn read(dir: &Directory, stream: &[u8]) -> Checked<Self> {
        let count = usize::from(u16_at(dir.get(b"maxp")?.data(stream)?, 4, "numGlyphs")?);
        let index = u16_at(dir.get(b"head")?.data(stream)?, 50, "indexToLocFormat")?;
        if count == 0 || index > 1 || dir.get(b"loca")?.len != (count + 1) * (2 << index) {
            return Err(Bad("loca length"));
        }
        Ok(Self {
            count,
            long: index != 0,
        })
    }
}

pub struct Tables<'a> {
    dir: Directory,
    stream: &'a [u8],
    size: usize,
}
impl Tables<'_> {
    pub fn sfnt_len(&self) -> usize {
        self.size
    }
    pub fn write(&self, out: &mut [u8]) -> Checked<()> {
        if out.len() != self.size {
            return Err(Storage);
        }
        out.fill(0);
        let dir = &self.dir;
        super::sfnt_header(out, dir.flavor, dir.count)?;
        for e in dir.all()?.iter().filter(|e| !e.transformed) {
            put(out, e.offset, e.data(self.stream)?)?;
        }
        if dir.transformed(b"glyf") {
            let g = dir.get(b"glyf")?;
            let l = dir.get(b"loca")?;
            let (before, after) = out.split_at_mut_checked(l.offset).ok_or(Storage)?;
            let glyf = before.get_mut(g.offset..g.offset + g.len).ok_or(Storage)?;
            let loca = after.get_mut(..l.len).ok_or(Storage)?;
            glyph::rebuild(
                g.data(self.stream)?,
                Shape::read(dir, self.stream)?,
                Some((glyf, loca)),
            )?;
        }
        if dir.transformed(b"hmtx") {
            self.metrics(out)?;
        }
        let head = dir.get(b"head")?;
        if head.len < 12 {
            return Err(Truncated("head checksum"));
        }
        put(out, head.offset + 8, &[0; 4])?;
        for (i, e) in dir.all()?.iter().enumerate() {
            let at = SFNT_HEADER + RECORD * i;
            let padded = out
                .get(e.offset..e.offset + e.len.next_multiple_of(4))
                .ok_or(Storage)?;
            let sum = checksum(padded);
            put(out, at, &e.tag)?;
            put(out, at + 4, &sum.to_be_bytes())?;
            put(out, at + 8, &(e.offset as u32).to_be_bytes())?;
            put(out, at + 12, &(e.len as u32).to_be_bytes())?;
        }
        let adjustment = 0xb1b0afbau32.wrapping_sub(checksum(out));
        put(out, head.offset + 8, &adjustment.to_be_bytes())
    }

    fn metrics(&self, out: &mut [u8]) -> Checked<()> {
        let dir = &self.dir;
        let shape = Shape::read(dir, self.stream)?;
        let longs = usize::from(u16_at(
            dir.get(b"hhea")?.data(self.stream)?,
            34,
            "numberOfHMetrics",
        )?);
        let e = dir.get(b"hmtx")?;
        let mut raw = Reader(e.data(self.stream)?);
        let flags = raw.byte()?;
        if !(1..=3).contains(&flags)
            || longs == 0
            || longs > shape.count
            || e.len != 2 * (shape.count + longs)
        {
            return Err(Bad("hmtx transform"));
        }
        let mut advances = Reader(raw.take(longs * 2)?);
        let (before, last) = out.split_at_mut_checked(e.offset).ok_or(Storage)?;
        let loca = dir.get(b"loca")?.output(before)?;
        let glyf = dir.get(b"glyf")?.output(before)?;
        let location = |i: usize| -> Checked<usize> {
            if shape.long {
                usize_at(loca, i * 4, "glyph offset")
            } else {
                Ok(usize::from(u16_at(loca, i * 2, "glyph offset")?) * 2)
            }
        };
        let mut at = 0;
        for i in 0..shape.count {
            if i < longs {
                put(last, at, advances.take(2)?)?;
                at += 2;
            }
            let mask = if i < longs { 1 } else { 2 };
            let bearing = if flags & mask == 0 {
                raw.word()?
            } else {
                let glyph = glyf
                    .get(location(i)?..location(i + 1)?)
                    .ok_or(Bad("glyph span"))?;
                if glyph.is_empty() {
                    0
                } else {
                    u16_at(glyph, 2, "glyph xMin")?
                }
            };
            put(last, at, &bearing.to_be_bytes())?;
            at += 2;
        }
        if !raw.0.is_empty() {
            return Err(Bad("hmtx length"));
        }
        Ok(())
    }
}

fn checksum(bytes: &[u8]) -> u32 {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .fold(0u32, |a, &word| a.wrapping_add(u32::from_be_bytes(word)))
}
