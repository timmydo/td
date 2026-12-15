//! Cursor and scroll policy over the indices visible after filtering.

/// Keep the cursor or fall back to its nearest visible predecessor.
pub fn cursor(shown: &[usize], previous: Option<usize>) -> Option<usize> {
    let end = previous.map_or(0, |index| shown.partition_point(|&item| item <= index));
    shown.get(end.saturating_sub(1)).copied()
}

fn shift(value: usize, delta: i64, last: usize) -> usize {
    let distance = usize::try_from(delta.unsigned_abs()).unwrap_or(usize::MAX);
    if delta < 0 {
        value.saturating_sub(distance)
    } else {
        value.saturating_add(distance)
    }
    .min(last)
}

pub fn step(position: usize, delta: i64, count: usize) -> Option<usize> {
    Some(shift(position, delta, count.checked_sub(1)?))
}

pub struct Grid {
    pub count: usize,
    pub columns: usize,
    pub rows: usize,
}

impl Grid {
    fn last(&self) -> usize {
        self.count
            .div_ceil(self.columns.max(1))
            .saturating_sub(self.rows)
    }

    pub fn scroll(&self, first: usize, delta: i64) -> usize {
        shift(first, delta, self.last())
    }

    pub fn reveal(&self, first: usize, position: Option<usize>) -> usize {
        let first = first.min(self.last());
        let Some(position) = position.filter(|&p| p < self.count) else {
            return first;
        };
        let row = position / self.columns.max(1);
        first
            .min(row)
            .max(row.saturating_add(1).saturating_sub(self.rows))
    }
}

/// Whole thumbnail boxes in display order with the cursor as close to
/// the middle as the two ends of the filmstrip allow.
pub fn film_boxes(
    band: Option<td_pixels::Rect>,
    shown: usize,
    position: usize,
    size: (u32, u32),
    gap: u32,
    top: u32,
) -> impl ExactSizeIterator<Item = (usize, td_pixels::Rect)> {
    let (width, height) = size;
    let band = band.unwrap_or(td_pixels::Rect {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    });
    let stride = u64::from(width) + u64::from(gap);
    let count = u64::from(band.width.saturating_sub(gap))
        .checked_div(stride)
        .unwrap_or(0) as usize;
    let count = count.min(shown);
    let first = position.saturating_sub(count / 2).min(shown - count);
    (0..count).map(move |offset| {
        let inset = u64::from(gap) + offset as u64 * stride;
        (
            first + offset,
            td_pixels::Rect {
                x: band.x.saturating_add(inset as i64),
                y: band.y.saturating_add(i64::from(top)),
                width,
                height,
            },
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtering_and_scroll_limits_keep_the_cursor_visible() {
        let shown = [2, 4, 6, 8, 10];
        assert_eq!(cursor(&shown, Some(1)), Some(2));
        assert_eq!(cursor(&shown, Some(6)), Some(6));
        assert_eq!(cursor(&shown, Some(7)), Some(6));
        assert_eq!(cursor(&[], Some(7)), None);
        let grid = Grid {
            count: 5,
            columns: 2,
            rows: 2,
        };
        assert_eq!(grid.scroll(0, i64::MAX), 1);
        assert_eq!(grid.scroll(1, i64::MIN), 0);
        assert_eq!(grid.reveal(0, Some(4)), 1);
        assert_eq!(grid.reveal(1, Some(0)), 0);
        assert_eq!(step(0, 1, 0), None);
    }
}
