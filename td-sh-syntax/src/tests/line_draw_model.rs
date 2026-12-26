//! A terminal's screen, as much of one as a line editor meets, for the tests
//! of what it draws.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use super::{columns, Terminal};
use std::collections::BTreeSet;
use td_std::prelude::*;

/// How a terminal goes about what terminals disagree on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kind {
    /// Holds the cursor on a full row until the next character.
    pub xenl: bool,
    /// Gives every character one cell, as td's does.
    pub single: bool,
    /// Joins and splits the rows it wrapped when it is resized.
    pub reflow: bool,
    /// Splits a wide character over two rows, as the Linux console does.
    pub splits: bool,
}

pub const XTERM: Kind = Kind {
    xenl: true,
    single: false,
    reflow: false,
    splits: false,
};

/// A cell with its marks; the second half of a wide character is empty.
type Row = (Vec<String>, bool);

#[derive(Clone, Debug)]
pub struct Model {
    pub kind: Kind,
    pub width: usize,
    pub height: usize,
    /// Everything ever on the screen, which is the last `height` of them.
    rows: Vec<Row>,
    /// The cursor's row in `rows`, and its column.
    row: usize,
    col: usize,
    pending: bool,
    /// Wrapping is off.
    fixed: bool,
    saved: (usize, usize),
    /// Movements that ran into the edge of the screen.
    pub clamped: usize,
}

fn blank(width: usize) -> Row {
    (vec![" ".to_string(); width], false)
}

impl Model {
    pub fn new(kind: Kind, width: usize, height: usize) -> Self {
        Self {
            kind,
            width,
            height,
            rows: vec![blank(width); height],
            row: 0,
            col: 0,
            pending: false,
            fixed: false,
            saved: (0, 0),
            clamped: 0,
        }
    }

    pub fn terminal(&self) -> Terminal {
        Terminal {
            width: Some(self.width as u16),
            height: Some(self.height as u16),
            dumb: false,
            single: self.kind.single,
            keeps: self.kind.single && !self.kind.reflow,
        }
    }

    fn top(&self) -> usize {
        self.rows.len() - self.height
    }

    fn line_feed(&mut self, wrapped: bool) {
        self.rows[self.row].1 = wrapped;
        self.row += 1;
        if self.row == self.rows.len() {
            self.rows.push(blank(self.width));
        }
        self.pending = false;
    }

    fn put(&mut self, c: char) {
        let mut cells = if self.kind.single { 1 } else { columns(c) };
        if cells == 0 {
            // On the character before it; there may be none on this row.
            let mut at = self.col - usize::from(!self.pending && self.col > 0);
            while self.rows[self.row].0[at].is_empty() {
                at -= 1;
            }
            self.rows[self.row].0[at].push(c);
            return;
        }
        self.pending &= !self.fixed;
        assert!(cells <= self.width, "{c:?} is wider than the terminal");
        let split = cells == 2 && self.kind.splits && !self.pending && self.col + 1 == self.width;
        if self.pending || (self.col + cells > self.width && !split) {
            self.line_feed(true);
            self.col = 0;
        }
        for (part, text) in [c.to_string(), String::new()].into_iter().enumerate() {
            if part == cells {
                break;
            }
            if split && part == 1 {
                self.line_feed(true);
                self.col = 0;
                cells = 1;
                self.rows[self.row].0[0] = " ".into();
                self.col = 1;
                break;
            }
            let (row, at) = (self.row, self.col + part);
            // Half a wide character is none.
            let line = &mut self.rows[row].0;
            if line[at].is_empty() && part == 0 {
                line[at - 1] = " ".into();
            }
            if line.get(at + 1).is_some_and(String::is_empty) {
                line[at + 1] = " ".into();
            }
            line[at] = text;
        }
        if split {
            return;
        }
        self.col += cells;
        if self.col == self.width {
            if self.kind.xenl || self.fixed {
                self.col -= 1;
                self.pending = true;
            } else {
                self.line_feed(true);
                self.col = 0;
            }
        }
    }

    fn erase(&mut self, row: usize, from: usize) {
        let width = self.width;
        if from > 0 && self.rows[row].0[from].is_empty() {
            self.rows[row].0[from - 1] = " ".into();
        }
        self.rows[row].0[from..width].fill(" ".to_string());
        self.rows[row].1 = false;
    }

    fn sequence(&mut self, digits: &str, last: char) {
        let count = digits.parse().unwrap_or(1usize);
        match last {
            'A' => {
                let up = count.min(self.row - self.top());
                self.clamped += count - up;
                self.row -= up;
            }
            'B' => {
                let down = count.min(self.rows.len() - 1 - self.row);
                self.clamped += count - down;
                self.row += down;
            }
            'C' => {
                let right = count.min(self.width - 1 - self.col);
                self.clamped += count - right;
                self.col += right;
            }
            'H' => (self.row, self.col) = (self.top(), 0),
            'K' => self.erase(self.row, self.col),
            'J' => {
                let from = if digits == "2" {
                    self.erase(self.top(), 0);
                    self.top()
                } else {
                    self.erase(self.row, self.col);
                    self.row
                };
                for row in from + 1..self.rows.len() {
                    self.erase(row, 0);
                }
            }
            'L' => {
                self.rows.insert(self.row, blank(self.width));
                self.rows.pop();
                // As td's terminal does; others may leave the row above going on.
                if self.kind.single && self.row > 0 {
                    self.rows[self.row - 1].1 = false;
                }
            }
            'h' | 'l' if digits == "?7" => {
                self.fixed = last == 'l';
                return;
            }
            'm' | 'h' | 'l' => return,
            _ => panic!("ESC [ {digits} {last}"),
        }
        self.pending = false;
    }

    /// The kernel turns a line feed into both, as the editor leaves it to.
    pub fn feed(&mut self, text: &str) {
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            match c {
                '\n' => {
                    // Only td's terminal takes this for the end of a line that was
                    // going on.
                    self.line_feed(self.wrapped(self.row) && !self.kind.single);
                    self.col = 0;
                }
                '\r' => (self.col, self.pending) = (0, false),
                '\u{8}' => (self.col, self.pending) = (self.col.saturating_sub(1), false),
                // The bell, and the two that switch character sets.
                '\u{7}' | '\u{e}' | '\u{f}' => {}
                '\x1b' => match chars.next() {
                    Some('[') => {
                        let mut digits = String::new();
                        let last = loop {
                            match chars.next().unwrap() {
                                c @ ('0'..='9' | ';' | '?') => digits.push(c),
                                c => break c,
                            }
                        };
                        self.sequence(&digits, last);
                    }
                    Some(']') => while chars.next().unwrap() != '\u{7}' {},
                    Some('(' | ')') => drop(chars.next()),
                    Some('7') => self.saved = (self.row - self.top(), self.col),
                    Some('8') => {
                        self.row = self.top() + self.saved.0;
                        self.col = self.saved.1;
                        self.pending = false;
                    }
                    other => panic!("ESC {other:?}"),
                },
                c if c.is_control() => panic!("{c:?} reached the terminal"),
                c => self.put(c),
            }
        }
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        if self.kind.reflow && width != self.width {
            self.reflow(width);
        } else if width != self.width {
            for (cells, wrapped) in &mut self.rows {
                cells.resize(width, " ".into());
                *wrapped = false;
            }
            if self.col >= width {
                self.col = width - 1;
            }
            self.pending = false;
        }
        self.width = width;
        // Blank rows below the cursor go first, then the top ones scroll off.
        for _ in height..self.height {
            let last = self.rows.last().unwrap();
            if self.rows.len() == self.row + 1 || last.0.iter().any(|cell| cell != " ") {
                break;
            }
            self.rows.pop();
        }
        for _ in self.height..height.max(self.height + height.saturating_sub(self.rows.len())) {
            self.rows.push(blank(width));
        }
        self.height = height;
        self.row = self.row.max(self.top());
    }

    fn reflow(&mut self, width: usize) {
        let mut rows = Vec::new();
        let mut cursor = (0, 0);
        let mut line: Vec<String> = Vec::new();
        let mut at = None;
        for (index, (cells, wrapped)) in self.rows.iter().enumerate() {
            if index == self.row {
                at = Some(line.len() + self.col);
            }
            line.extend(cells.iter().cloned());
            if *wrapped {
                continue;
            }
            while line.last().is_some_and(|cell| cell == " ") {
                line.pop();
            }
            let mut row = Vec::new();
            for (index, cell) in line.iter().enumerate() {
                let cells = 1 + usize::from(line.get(index + 1).is_some_and(String::is_empty));
                if row.len() + cells > width && !cell.is_empty() {
                    row.resize(width, " ".into());
                    rows.push((std::mem::take(&mut row), true));
                }
                if at == Some(index) {
                    cursor = (rows.len(), row.len());
                }
                row.push(cell.clone());
            }
            if let Some(past) = at.filter(|at| *at >= line.len()) {
                cursor = (rows.len(), (row.len() + past - line.len()).min(width - 1));
            }
            at = None;
            row.resize(width, " ".into());
            rows.push((row, false));
            line.clear();
        }
        (self.rows, self.row, self.col) = (rows, cursor.0, cursor.1);
        self.pending = false;
    }

    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }

    /// Where the next character would go.
    pub fn pen(&self) -> (usize, usize) {
        if self.pending {
            (self.row + 1, 0)
        } else {
            (self.row, self.col)
        }
    }

    /// Every row from the first, without the blank ones after the last text.
    pub fn text(&self) -> Vec<String> {
        let mut rows: Vec<String> = (0..self.rows.len()).map(|row| self.row_text(row)).collect();
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        rows
    }

    pub fn row_text(&self, row: usize) -> String {
        self.rows
            .get(row)
            .map(|(cells, _)| cells.concat().trim_end().to_string())
            .unwrap_or_default()
    }

    pub fn wrapped(&self, row: usize) -> bool {
        self.rows.get(row).is_some_and(|row| row.1)
    }

    /// The rows on the screen, as indices into the whole.
    pub fn screen(&self) -> core::ops::Range<usize> {
        self.top()..self.rows.len()
    }

    /// The text of the line `row` ends, as a selection of it copies.
    pub fn copied(&self, row: usize) -> String {
        let mut first = row;
        while first > 0 && self.rows[first - 1].1 {
            first -= 1;
        }
        (first..=row)
            .map(|row| self.rows[row].0.concat())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    /// The kinds of terminal every test draws on.
    pub fn kinds() -> Vec<Kind> {
        let mut seen = BTreeSet::new();
        let mut kinds = Vec::new();
        for bits in 0..16u8 {
            let bit = |at: u8| bits & (1 << at) != 0;
            let kind = Kind {
                xenl: !bit(0),
                single: bit(1),
                reflow: bit(2),
                splits: bit(3) && !bit(1) && !bit(2),
            };
            if seen.insert((kind.xenl, kind.single, kind.reflow, kind.splits)) {
                kinds.push(kind);
            }
        }
        kinds
    }
}
