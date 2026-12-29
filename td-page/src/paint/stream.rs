//! An immutable paint reply for one window-issued damage request.
//! This is the command transport only. Images and page fonts must
//! already have been admitted independently by the receiver.
use super::{area, covers, Draw, GlyphStyle, Primitive, Rect, Scale, BLEND, MAX_PAINT, PANES};
use td_draw::{Surface, TextFamily, Weight};
use td_font::prose::Size;
use td_font::style::Style;

const MAGIC: &[u8] = b"TDP1";
const HEADER: usize = 16;
// Limit atlas rebuilds even for a small damage rectangle.
const MAX_RUNS: usize = 256;
pub const MAX_BYTES: usize = HEADER + 33 * MAX_PAINT;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Storage,
    Format,
    Stale,
    Bounds,
    Resource,
    Work,
}

/// The receiver supplies these from its pending request. Each request
/// has its own ticket, even for two paints of the same page.
#[derive(Clone, Copy)]
pub struct Request {
    pub ticket: u64,
    pub surface: Surface,
    pub pane: Rect,
    pub damage: Rect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Resource {
    Face(u8),
    Picture(u64, Rect),
}

pub struct Encoder<'a> {
    output: &'a mut [u8],
    used: usize,
    count: u32,
    error: Option<Error>,
}

impl<'a> Encoder<'a> {
    pub fn new(output: &'a mut [u8], ticket: u64) -> Result<Self, Error> {
        let mut w = Self {
            output,
            used: 0,
            count: 0,
            error: None,
        };
        w.put(MAGIC)?;
        w.put(&ticket.to_le_bytes())?;
        w.put(&u32::MAX.to_le_bytes())?;
        Ok(w)
    }

    /// Suitable for paint's infallible sink. Never finish a prefix.
    pub fn draw(&mut self, draw: Draw) {
        if self.error.is_none() {
            self.error = self.command(draw).err();
        }
    }

    pub fn finish(self) -> Result<&'a [u8], Error> {
        if let Some(e) = self.error {
            return Err(e);
        }
        self.output
            .get_mut(12..HEADER)
            .ok_or(Error::Storage)?
            .copy_from_slice(&self.count.to_le_bytes());
        self.output.get(..self.used).ok_or(Error::Storage)
    }

    fn put(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let end = self.used.checked_add(bytes.len()).ok_or(Error::Storage)?;
        self.output
            .get_mut(self.used..end)
            .ok_or(Error::Storage)?
            .copy_from_slice(bytes);
        self.used = end;
        Ok(())
    }

    fn point(&mut self, x: i64, y: i64) -> Result<(), Error> {
        for v in [x, y] {
            self.put(&i32::try_from(v).map_err(|_| Error::Bounds)?.to_le_bytes())?;
        }
        Ok(())
    }

    fn rect(&mut self, r: Rect) -> Result<(), Error> {
        self.point(r.x, r.y)?;
        self.put(&r.width.to_le_bytes())?;
        self.put(&r.height.to_le_bytes())
    }

    fn command(&mut self, draw: Draw) -> Result<(), Error> {
        if self.count as usize >= MAX_PAINT {
            return Err(Error::Work);
        }
        self.count += 1;
        let c = draw.clip;
        for n in [c.x, c.y, i64::from(c.width), i64::from(c.height)] {
            self.put(&u16::try_from(n).map_err(|_| Error::Bounds)?.to_le_bytes())?;
        }
        match draw.primitive {
            Primitive::Fill { rect, color } => {
                if !covers(rect, c) {
                    return Err(Error::Bounds);
                }
                self.put(&[0])?;
                self.put(&color.to_le_bytes())
            }
            Primitive::Glyph {
                x,
                y,
                scalar,
                style,
            } => {
                self.put(&[1])?;
                self.point(x, y)?;
                self.put(&u32::from(scalar).to_le_bytes())?;
                self.put(&style.ink.to_le_bytes())?;
                self.put(&style.background.to_le_bytes())?;
                let mut flags = match style.font_style {
                    Style::Regular => 0,
                    Style::Bold => 1,
                    Style::Italic => 2,
                    Style::BoldItalic => 3,
                };
                if style.weight == Weight::Medium {
                    flags |= 4
                }
                let size = if style.size.is_default() {
                    0
                } else {
                    u8::try_from(style.size.pixels(Scale::default())).map_err(|_| Error::Bounds)?
                };
                // Keep the record length. Four built-in families plus every
                // u8 page index need one high bit in the flag byte.
                let family = style.family.code();
                flags |= ((family >> 8) as u8) << 3;
                self.put(&[flags, family as u8, size])
            }
            Primitive::Image { id, rect } => {
                self.put(&[2])?;
                self.rect(rect)?;
                self.put(&id.to_le_bytes())
            }
            // Hint-face marks belong to the window.
            Primitive::Mark { .. } => Err(Error::Format),
        }
    }
}

struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let (head, tail) = self.0.split_first_chunk::<N>().ok_or(Error::Format)?;
        self.0 = tail;
        Ok(*head)
    }
    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.take()?))
    }
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    fn coord(&mut self) -> Result<i64, Error> {
        Ok(i64::from(i32::from_le_bytes(self.take()?)))
    }
    fn rect(&mut self) -> Result<Rect, Error> {
        Ok(Rect {
            x: self.coord()?,
            y: self.coord()?,
            width: self.u32()?,
            height: self.u32()?,
        })
    }
    fn draw(&mut self) -> Result<Draw, Error> {
        let clip = Rect {
            x: self.u16()?.into(),
            y: self.u16()?.into(),
            width: self.u16()?.into(),
            height: self.u16()?.into(),
        };
        let primitive = match self.take()? {
            [0] => Primitive::Fill {
                rect: clip,
                color: self.u32()?,
            },
            [1] => {
                let (x, y) = (self.coord()?, self.coord()?);
                let scalar = char::from_u32(self.u32()?).ok_or(Error::Format)?;
                let ink = self.u32()?;
                let background = self.u32()?;
                let [flags, family, size] = self.take()?;
                if flags > 15 {
                    return Err(Error::Format);
                }
                let code = u16::from(family) | (u16::from(flags >> 3) << 8);
                let family = match code {
                    0 => TextFamily::Cell,
                    1 => TextFamily::Sans,
                    2 => TextFamily::Serif,
                    3 => TextFamily::Mono,
                    n => TextFamily::Page(u8::try_from(n - 4).map_err(|_| Error::Resource)?),
                };
                let size = if size == 0 {
                    Size::DEFAULT
                } else {
                    Size::new(size.into()).map_err(|_| Error::Format)?
                };
                let style = GlyphStyle {
                    ink,
                    background,
                    family,
                    size,
                    weight: if flags & 4 == 0 {
                        Weight::Regular
                    } else {
                        Weight::Medium
                    },
                    font_style: Style::from_flags(flags & 1 != 0, flags & 2 != 0),
                };
                Primitive::Glyph {
                    x,
                    y,
                    scalar,
                    style,
                }
            }
            [2] => Primitive::Image {
                rect: self.rect()?,
                id: u64::from_le_bytes(self.take()?),
            },
            _ => return Err(Error::Format),
        };
        Ok(Draw { clip, primitive })
    }
}

/// Validate the entire reply before the first draw. The caller supplies
/// a stable, frame-local resource table and retains it during replay.
/// A picture grant checks both the id and the destination rectangle.
pub fn replay(
    bytes: &[u8],
    request: Request,
    admitted: impl Fn(Resource) -> bool,
    mut sink: impl FnMut(Draw),
) -> Result<usize, Error> {
    if bytes.len() > MAX_BYTES {
        return Err(Error::Work);
    }
    request.surface.check().map_err(|_| Error::Bounds)?;
    if !covers(request.surface.bounds(), request.pane)
        || !covers(request.pane, request.damage)
        || area(request.damage) == 0
    {
        return Err(Error::Bounds);
    }
    let mut r = Reader(bytes);
    if r.take::<4>()? != MAGIC {
        return Err(Error::Format);
    }
    if u64::from_le_bytes(r.take()?) != request.ticket {
        return Err(Error::Stale);
    }
    let count = r.u32()? as usize;
    if count > MAX_PAINT {
        return Err(Error::Work);
    }
    let body = r.0;
    let mut remaining = area(request.pane) * PANES;
    let mut last_face = None;
    let mut runs = 0;
    for _ in 0..count {
        let Draw { clip, primitive } = r.draw()?;
        if area(clip) == 0 || !covers(request.damage, clip) {
            return Err(Error::Bounds);
        }
        let cost = match primitive {
            Primitive::Fill { .. } => area(clip),
            Primitive::Image { rect, id } => {
                if !covers(rect, clip) {
                    return Err(Error::Bounds);
                }
                if !admitted(Resource::Picture(id, rect)) {
                    return Err(Error::Resource);
                }
                area(clip) * BLEND
            }
            Primitive::Glyph { style, .. } => {
                if let TextFamily::Page(n) = style.family {
                    if !admitted(Resource::Face(n)) {
                        return Err(Error::Resource);
                    }
                }
                // Changing family or size may rebuild the glyph atlas.
                let pixels = style.size.pixels(request.surface.scale);
                let key = (style.family, pixels);
                if last_face != Some(key) {
                    runs += 1;
                    if runs > MAX_RUNS {
                        return Err(Error::Work);
                    }
                    last_face = Some(key);
                }
                // A missing prose face can fall back to a full cell.
                let em = u64::from(pixels.max(Size::DEFAULT.pixels(request.surface.scale)));
                em * em
            }
            Primitive::Mark { .. } => return Err(Error::Format),
        };
        remaining = remaining.checked_sub(cost).ok_or(Error::Work)?;
    }
    if !r.0.is_empty() {
        return Err(Error::Format);
    }
    let mut checked = Reader(body);
    for _ in 0..count {
        sink(checked.draw()?);
    }
    Ok(count)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests;
