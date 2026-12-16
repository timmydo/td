//! Straight RGBA backing for opted-in HTML canvas elements.
mod image;
mod path;
use super::*;
use td_alloc::Budget;
use td_css::values::{color_value, ColorValue};

const AXIS: usize = 4096;
const PIXELS: usize = 1 << 21;
const TOTAL: usize = 2 * PIXELS;
const CONTEXTS: usize = 128;
const LIMIT: BindingError = BindingError::Range("Canvas limit exceeded");
const BAD: Termination = Termination::Fault(Fault::Corrupt);

struct Bitmap {
    id: NodeId,
    pixels: BudgetVec<u8>,
    revision: u64,
    serial: u64,
}

pub(crate) struct Bitmaps {
    items: BudgetVec<Bitmap>,
    revision: u64,
    serial: u64,
    pub dirty: bool,
}

fn axis(raw: Option<&str>, default: usize) -> usize {
    let Some(raw) = raw.filter(|s| s.len() <= 64) else {
        return default;
    };
    let digits = raw.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let digits = digits.strip_prefix('+').unwrap_or(digits);
    let mut n = 0;
    let mut any = false;
    for b in digits.bytes().take_while(u8::is_ascii_digit) {
        any = true;
        n = n * 10 + usize::from(b - b'0');
        if n > AXIS {
            return AXIS + 1;
        }
    }
    if any {
        n
    } else {
        default
    }
}

pub(super) fn dimensions(doc: &Document, id: NodeId) -> Option<(usize, usize)> {
    let e = doc.node(id)?.element()?;
    if e.namespace != Namespace::Html || e.name.as_str() != "canvas" {
        return None;
    }
    Some((
        axis(e.attribute("width"), 300),
        axis(e.attribute("height"), 150),
    ))
}

fn cleared(
    host: &mut dyn Host,
    call: &mut Binding<'_>,
    size: usize,
) -> Result<BudgetVec<u8>, BindingError> {
    let mut pixels = call.byte_storage(size)?;
    let zeros = [0; 4096];
    while pixels.len() < size {
        check(host)?;
        let len = (size - pixels.len()).min(zeros.len());
        pixels
            .try_extend_from_slice(zeros.get(..len).ok_or(BAD)?)
            .map_err(Termination::from)?;
    }
    Ok(pixels)
}

impl Bitmaps {
    pub fn new(b: &Budget) -> Result<Self, Termination> {
        Ok(Self {
            items: BudgetVec::new(b)?,
            revision: 0,
            serial: 0,
            dirty: false,
        })
    }
    pub fn bytes(&self) -> usize {
        self.items.iter().map(|b| b.pixels.len()).sum()
    }
    pub fn version(&self) -> u64 {
        self.revision
    }
    pub fn size(&self, doc: &Document, id: NodeId) -> Option<(usize, usize)> {
        let (width, height) = dimensions(doc, id)?;
        Some((width.min(AXIS), height.min(AXIS)))
    }
    pub fn read(&self, doc: &Document, id: NodeId) -> Option<crate::Canvas<'_>> {
        let (width, height) = self.size(doc, id)?;
        let backing = self.items.iter().find(|b| b.id == id);
        Some(crate::Canvas {
            width,
            height,
            rgba: backing.map_or(&[], |b| b.pixels.as_slice()),
            revision: backing.map_or(0, |b| b.revision),
        })
    }
    pub fn forget(&mut self, id: NodeId) {
        if let Some(i) = self.items.iter().position(|b| b.id == id) {
            self.items.remove(i);
        }
    }

    fn admit(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
        id: NodeId,
        w: usize,
        h: usize,
    ) -> Result<u64, BindingError> {
        if let Some(bitmap) = self.items.iter().find(|b| b.id == id) {
            return Ok(bitmap.serial);
        }
        let count = w * h;
        if w > AXIS
            || h > AXIS
            || count > PIXELS
            || self.items.len() >= CONTEXTS
            || self.bytes() / 4 + count > TOTAL
        {
            return Ok(0);
        }
        call.charge(count as u32);
        let pixels = cleared(host, call, count * 4)?;
        self.serial = self
            .serial
            .checked_add(1)
            .filter(|n| *n < 1 << 53)
            .ok_or(BAD)?;
        self.items
            .try_push(Bitmap {
                id,
                pixels,
                serial: self.serial,
                revision: 0,
            })
            .map_err(Termination::from)?;
        Ok(self.serial)
    }
}

// Source over in straight alpha. Keep roundoff out of transparent colours.
fn blend(dst: &mut [u8], src: [u8; 4]) -> Result<(), Termination> {
    let [red, green, blue, alpha] = src;
    let [r, g, b, a] = dst else { return Err(BAD) };
    let fore = u32::from(alpha) * 255;
    let back = u32::from(*a) * (255 - u32::from(alpha));
    let sum = fore + back;
    if sum != 0 {
        let channel = |x, y| ((u32::from(x) * fore + u32::from(y) * back + sum / 2) / sum) as u8;
        *r = channel(red, *r);
        *g = channel(green, *g);
        *b = channel(blue, *b);
        *a = ((sum + 127) / 255) as u8;
    }
    Ok(())
}

fn color(
    host: &mut dyn Host,
    call: &mut Binding<'_>,
    out: &mut BudgetString,
) -> Result<Reply<'static>, BindingError> {
    out.clear();
    if !bounded_string(host, out, call.text(3)?, 256)? {
        return Ok(Reply::Null);
    }
    call.charge(out.len() as u32);
    let css = out.trim_matches([' ', '\r', '\n', '\t', '\x0c']);
    if css.starts_with('\u{feff}') {
        return Ok(Reply::Null);
    }
    let parsed =
        td_css::syntax::parse_components_with_budget(css, out.budget()).and_then(|parts| {
            if parts.errors() == 0 {
                color_value(parts.value())
            } else {
                Ok(None)
            }
        });
    let c = match parsed {
        Ok(Some(ColorValue::Color(c))) => c,
        Err(td_css::Error::Memory(e)) => return Err(Termination::from(e).into()),
        _ => return Ok(Reply::Null),
    };
    Ok(Reply::Number(f64::from(u32::from_be_bytes([
        c.red, c.green, c.blue, c.alpha,
    ]))))
}

impl Dom {
    pub(super) fn canvas_call(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'static>, BindingError> {
        let id = self.resolve(call.number(1)?)?;
        check(host)?;
        let doc = self.tree.document();
        if let Some(e) = doc.node(id).and_then(|n| n.element()) {
            call.charge(e.attributes.len() as u32)
        }
        if let Some(maps) = &self.canvases {
            call.charge(maps.items.len() as u32);
        }
        let op = call.text(2)?;
        let is = |name: &[u8]| op.same(StrView::Latin1(name));
        let dims = dimensions(doc, id);
        if is(b"is") {
            return Ok(Reply::Bool(self.canvases.is_some() && dims.is_some()));
        }
        let (width, height) = dims.ok_or(BindingError::Type("Expected a canvas"))?;
        if is(b"drawImage") {
            let source = self.resolve(call.number(3)?)?;
            let (sw, sh) =
                dimensions(doc, source).ok_or(BindingError::Type("Expected a canvas"))?;
            if let Some(element) = doc.node(source).and_then(|n| n.element()) {
                call.charge(element.attributes.len() as u32);
            }
            let maps = self.canvases.as_mut().ok_or(BAD)?;
            call.charge((maps.items.len() * 2) as u32);
            if image::draw(
                host,
                call,
                maps,
                image::Surface {
                    id: source,
                    width: sw,
                    height: sh,
                },
                image::Surface { id, width, height },
            )? {
                self.canvas_changed(id)?;
            }
            return Ok(Reply::Undefined);
        }
        let maps = self.canvases.as_mut().ok_or(BAD)?;
        if is(b"width") {
            return Ok(Reply::Number(width.min(AXIS) as f64));
        }
        if is(b"height") {
            return Ok(Reply::Number(height.min(AXIS) as f64));
        }
        if is(b"context") {
            return Ok(Reply::Number(
                maps.admit(host, call, id, width, height)? as f64
            ));
        }
        if is(b"color") {
            return color(host, call, &mut self.scratch);
        }
        let read = is(b"read");
        let put = is(b"put");
        let fill = is(b"fill");
        let clear = is(b"clear");
        let path = is(b"path");
        if !read && !put && !fill && !clear && !path {
            return Err(BAD.into());
        }
        let Some(dst) = maps.items.iter_mut().find(|b| b.id == id) else {
            return Err(LIMIT);
        };
        if path {
            if !path::paint(host, call, dst, width, height)? {
                return Ok(Reply::Undefined);
            }
        } else {
            let num = |i| call.number(i).map(|n| i64::from(n as i32));
            let (x, y, w, h) = (num(3)?, num(4)?, num(5)?, num(6)?);
            if (read || put)
                && (w <= 0 || h <= 0 || w > AXIS as i64 || h > AXIS as i64 || w * h > PIXELS as i64)
            {
                return Err(LIMIT);
            }
            if read {
                let n = (w * h) as usize;
                call.charge(n as u32);
                let mut pixels = call.byte_storage(n * 4)?;
                for row in y..y + h {
                    check(host)?;
                    for col in x..x + w {
                        let pixel = if (0..width as i64).contains(&col)
                            && (0..height as i64).contains(&row)
                        {
                            let i = (row as usize * width + col as usize) * 4;
                            dst.pixels.get(i..i + 4).ok_or(BAD)?
                        } else {
                            &[0; 4]
                        };
                        pixels
                            .try_extend_from_slice(pixel)
                            .map_err(Termination::from)?;
                    }
                }
                return Ok(Reply::ArrayBuffer(pixels));
            }
            let bound = |a: i64, b: i64, max: usize| {
                a.min(b).clamp(0, max as i64) as usize..a.max(b).clamp(0, max as i64) as usize
            };
            // Rectangles pass both edges so large coordinates saturate
            // independently. Pixel uploads pass a bounded size.
            let xs = bound(x, if put { x + w } else { w }, width);
            let ys = bound(y, if put { y + h } else { h }, height);
            call.charge((xs.len() * ys.len()) as u32);
            let rgba = if fill {
                (call.number(7)? as u32).to_be_bytes()
            } else {
                [0; 4]
            };
            let source = if put {
                Some(
                    call.buffer_source(7)?
                        .filter(|data| data.len() == (w * h * 4) as usize)
                        .ok_or(BindingError::Type("Invalid ImageData"))?,
                )
            } else {
                None
            };
            if xs.is_empty() || ys.is_empty() {
                return Ok(Reply::Undefined);
            }
            for row in ys {
                check(host)?;
                for col in xs.start..xs.end {
                    let i = (row * width + col) * 4;
                    let pixel = dst.pixels.get_mut(i..i + 4).ok_or(BAD)?;
                    if let Some(data) = source {
                        let from = (((row as i64 - y) * w + col as i64 - x) * 4) as usize;
                        pixel.copy_from_slice(data.get(from..from + 4).ok_or(BAD)?);
                    } else if clear {
                        pixel.fill(0)
                    } else {
                        blend(pixel, rgba)?
                    }
                }
            }
        }
        call.charge(maps.items.len() as u32);
        self.canvas_changed(id)?;
        Ok(Reply::Undefined)
    }

    fn canvas_changed(&mut self, id: NodeId) -> Result<(), Termination> {
        let maps = self.canvases.as_mut().ok_or(BAD)?;
        let dst = maps.items.iter_mut().find(|b| b.id == id).ok_or(BAD)?;
        maps.revision = maps.revision.checked_add(1).ok_or(BAD)?;
        dst.revision = maps.revision;
        let attached = self.event_target(id) == id;
        if attached {
            self.canvases.as_mut().ok_or(BAD)?.dirty = true
        }
        Ok(())
    }
}
