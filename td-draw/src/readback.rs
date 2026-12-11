//! Visible scene text on the surface's fixed-cell grid.

use crate::Surface;
use td_font::prose::{GeometryError, CELL_HEIGHT, CELL_WIDTH};

#[derive(Clone, Copy, Debug)]
pub struct Grid {
    rows: usize,
    columns: usize,
    cell_width: usize,
    cell_height: usize,
}

impl Grid {
    pub fn new(surface: Surface) -> Result<Self, GeometryError> {
        surface.check()?;
        let cell_width = CELL_WIDTH * surface.scale.value();
        let cell_height = CELL_HEIGHT * surface.scale.value();
        Ok(Self {
            rows: surface.height / cell_height,
            columns: surface.width / cell_width,
            cell_width,
            cell_height,
        })
    }

    pub fn rows(self) -> usize {
        self.rows
    }
    pub fn columns(self) -> usize {
        self.columns
    }
    pub fn cell_width(self) -> usize {
        self.cell_width
    }
    pub fn cell_height(self) -> usize {
        self.cell_height
    }

    /// Proportional lines may extend to twice the physical column count.
    pub fn row_slots(self) -> usize {
        self.columns * 2
    }
    pub fn slots(self) -> usize {
        self.rows * self.row_slots()
    }

    pub fn text(self, cells: &[char]) -> Result<Text<'_>, GeometryError> {
        let cells = cells.get(..self.slots()).ok_or(GeometryError::Limit)?;
        Ok(Text {
            cells,
            stride: self.row_slots(),
        })
    }
}

/// Rows with trailing whitespace removed, up to the last nonblank row.
pub struct Text<'a> {
    cells: &'a [char],
    stride: usize,
}

impl Text<'_> {
    fn lines(&self) -> impl Iterator<Item = (usize, &[char])> {
        self.cells
            .chunks(self.stride.max(1))
            .enumerate()
            .filter_map(|(i, row)| {
                let end = row.iter().rposition(|c| !c.is_whitespace())?;
                Some((i, row.get(..=end)?))
            })
    }

    pub fn utf8_len(&self) -> usize {
        let (bytes, breaks) = self.lines().fold((0, 0), |(bytes, _), (i, row)| {
            (bytes + row.iter().map(|c| c.len_utf8()).sum::<usize>(), i)
        });
        bytes + breaks
    }

    pub fn chars(&self) -> impl Iterator<Item = char> + '_ {
        let mut previous = 0;
        self.lines().flat_map(move |(index, row)| {
            let breaks = index - previous;
            previous = index;
            core::iter::repeat_n('\n', breaks).chain(row.iter().copied())
        })
    }

    /// Write complete UTF-8. Short storage remains untouched.
    pub fn encode_into<'a>(&self, storage: &'a mut [u8]) -> Result<&'a str, GeometryError> {
        let output = storage
            .get_mut(..self.utf8_len())
            .ok_or(GeometryError::Limit)?;
        let mut remaining = &mut *output;
        for scalar in self.chars() {
            let (slot, rest) = remaining
                .split_at_mut_checked(scalar.len_utf8())
                .ok_or(GeometryError::Limit)?;
            scalar.encode_utf8(slot);
            remaining = rest;
        }
        core::str::from_utf8(output).map_err(|_| GeometryError::InvalidArgument)
    }
}
