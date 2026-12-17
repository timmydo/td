//! Build a complete, ordered list before submitting any part of a frame.
use super::{span, Blit, Chip, Dispatch, Error, Target};
use core::ops::Range;

/// Damage in output coordinates. Supply the union owed by the chosen
/// slot, or the entire output if its prior contents are unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u16,
    pub height: u16,
}

/// An unscaled, already cropped layer. Its source is stable and resident
/// until the last dispatch reading it has retired.
#[derive(Clone, Copy, Debug)]
pub struct Layer {
    pub source: Target,
    pub x: i32,
    pub y: i32,
    pub mode: Blit,
}

/// Each step requires the previous step's writes to be visible.
#[derive(Debug, Default)]
pub enum Step {
    /// Caller-provided scratch. Never occurs in a successful plan.
    #[default]
    Unused,
    Fill(Dispatch<28>),
    Copy(Dispatch<30>),
    Over(Dispatch<30>),
    Glyphs(Dispatch<35>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError {
    Invalid(Error),
    Capacity,
}

impl From<Error> for PlanError {
    fn from(error: Error) -> Self {
        Self::Invalid(error)
    }
}

impl Rect {
    fn bounds(x: i32, y: i32, t: Target) -> Self {
        Self {
            x,
            y,
            width: t.width,
            height: t.height,
        }
    }

    fn intersect(self, other: Self) -> Option<Self> {
        fn axis(a: i32, n: u16, b: i32, m: u16) -> Option<(i32, u16)> {
            let start = a.max(b);
            let end = (i64::from(a) + i64::from(n)).min(i64::from(b) + i64::from(m));
            let len = u16::try_from(end - i64::from(start)).ok()?;
            (len != 0).then_some((start, len))
        }
        let (x, width) = axis(self.x, self.width, other.x, other.width)?;
        let (y, height) = axis(self.y, self.height, other.y, other.height)?;
        Some(Self {
            x,
            y,
            width,
            height,
        })
    }

    // The intersection lies inside the validated surface. Keep the
    // full row pitch even when the first column has been clipped.
    fn view(self, surface: Target, left: i32, top: i32) -> Result<Target, Error> {
        let x = u16::try_from(i64::from(self.x) - i64::from(left)).map_err(|_| Error::Offset)?;
        let y = u16::try_from(i64::from(self.y) - i64::from(top)).map_err(|_| Error::Offset)?;
        let offset = u64::from(y) * u64::from(surface.pitch) + u64::from(x) * 4;
        Ok(Target {
            base: surface.base.checked_add(offset).ok_or(Error::Address)?,
            bytes: surface.bytes.checked_sub(offset).ok_or(Error::Length)?,
            width: self.width,
            height: self.height,
            ..surface
        })
    }
}

impl Layer {
    fn visible(self, damage: Rect) -> Option<Rect> {
        damage.intersect(Rect::bounds(self.x, self.y, self.source))
    }
}

/// Reserve three consecutive 256-byte program slots in fill, copy, over
/// order. The caller owns all allocations and excludes physical aliases.
#[derive(Clone, Copy, Debug)]
pub struct Scene {
    pub chip: Chip,
    pub programs: u64,
    pub output: Target,
    pub background: [u8; 3],
}

fn overlaps(a: &Range<u64>, b: &Range<u64>) -> bool {
    a.start < b.end && b.start < a.end
}

impl Scene {
    /// Layers are bottom to top. Only the returned prefix may be submitted.
    /// On error discard the plan and draw the frame on the CPU.
    pub fn plan<'a>(
        &self,
        damage: Rect,
        layers: &[Layer],
        slots: &'a mut [Step],
    ) -> Result<&'a [Step], PlanError> {
        let programs = span(self.programs, 3 * 256, 256)?;
        let output = self.output.check(self.programs)?;
        if overlaps(&programs, &output) {
            return Err(Error::Overlap.into());
        }
        let Some(damage) = damage.intersect(Rect::bounds(0, 0, self.output)) else {
            return Ok(&[]);
        };
        // A full opaque cover replaces both the clear and all lower layers.
        let cover = layers
            .iter()
            .rposition(|layer| layer.mode == Blit::Copy && layer.visible(damage) == Some(damage));
        let visible = || {
            layers
                .iter()
                .skip(cover.unwrap_or(0))
                .filter_map(|layer| layer.visible(damage).map(|area| (layer, area)))
        };
        let mut needed = usize::from(cover.is_none());
        for (layer, _) in visible() {
            let input = layer.source.check(self.programs)?;
            if overlaps(&input, &programs) || overlaps(&input, &output) {
                return Err(Error::Overlap.into());
            }
            needed = needed.checked_add(1).ok_or(PlanError::Capacity)?;
        }
        let steps = slots.get_mut(..needed).ok_or(PlanError::Capacity)?;
        let mut next = steps.iter_mut();
        if cover.is_none() {
            let target = damage.view(self.output, 0, 0)?;
            *next.next().ok_or(PlanError::Capacity)? =
                Step::Fill(self.chip.fill(self.programs, target, self.background)?);
        }
        for (layer, area) in visible() {
            let src = area.view(layer.source, layer.x, layer.y)?;
            let dst = area.view(self.output, 0, 0)?;
            *next.next().ok_or(PlanError::Capacity)? = match layer.mode {
                Blit::Copy => {
                    Step::Copy(self.chip.blit(self.programs + 256, src, dst, layer.mode)?)
                }
                Blit::Over => {
                    Step::Over(self.chip.blit(self.programs + 512, src, dst, layer.mode)?)
                }
            };
        }
        Ok(steps)
    }
}
