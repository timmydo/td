//! File choices are byte ranges of one pinned, display-sanitized preview.
//! No filename from a patch is ever a pathspec or a landing target.

use super::{scroll_by, scroll_top, App, Document, Frame, Key, Reviewing, Style, CYAN, KEYS_HINT};
use std::io;
use std::ops::Range;
use std::sync::Arc;

struct Patch {
    bytes: Range<usize>,
    added: usize,
    removed: usize,
}

#[derive(Default)]
pub(super) struct Files {
    patches: Vec<Patch>,
    // Row zero is always the complete review.
    focus: usize,
    cursor: Option<usize>,
    top: usize,
}

impl Files {
    pub(super) fn index(
        doc: &Document,
        diff_lines: usize,
        admission: &td_alloc::Budget,
    ) -> io::Result<Self> {
        let mut files = Self::default();
        // Work backwards from the patch. A commit message can quote a diff.
        if diff_lines == 0 {
            return Ok(files);
        }
        let mut offset = doc
            .text
            .rmatch_indices('\n')
            .nth(diff_lines - 1)
            .map_or(0, |(i, _)| i + 1);
        let mut in_hunk = false;
        for line in doc.text.get(offset..).unwrap_or_default().split('\n') {
            if line.starts_with("diff --git ") {
                if let Some(previous) = files.patches.last_mut() {
                    previous.bytes.end = offset.saturating_sub(1);
                }
                td_alloc::push_in(
                    admission,
                    &mut files.patches,
                    Patch {
                        bytes: offset..doc.text.len(),
                        added: 0,
                        removed: 0,
                    },
                )
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
                in_hunk = false;
            } else if line.starts_with("@@ ") {
                in_hunk = true;
            } else if let Some(p) = files.patches.last_mut().filter(|_| in_hunk) {
                p.added += usize::from(line.starts_with('+'));
                p.removed += usize::from(line.starts_with('-'));
            }
            offset += line.len() + 1;
        }
        Ok(files)
    }

    fn selected(&self) -> Option<&Patch> {
        self.patches.get(self.focus.checked_sub(1)?)
    }

    fn choose(&mut self, index: usize) {
        self.focus = index.min(self.patches.len());
        self.cursor = None;
    }

    pub(super) fn wheel(&mut self, delta: isize, rows: usize) {
        if let Some(cursor) = self.cursor {
            self.move_to(cursor.saturating_add_signed(delta), rows);
        }
    }

    fn move_to(&mut self, index: usize, rows: usize) {
        let index = index.min(self.patches.len());
        self.cursor = Some(index);
        self.top = scroll_top(index, self.top, rows.saturating_sub(2));
    }

    pub(super) fn focused(&self) -> bool {
        self.focus != 0 || self.cursor.is_some()
    }

    // None leaves the key to the review. Drain queued keys when a transition
    // reveals the landing commands again.
    pub(super) fn key(&mut self, key: Key, rows: usize) -> Option<bool> {
        let was_focused = self.focused();
        if key == Key::Char('a') {
            self.choose(0);
        } else if let Some(cursor) = self.cursor {
            match key {
                Key::Enter | Key::Right | Key::Char('l') => self.choose(cursor),
                Key::Esc | Key::Left | Key::Char('q' | 'f' | 'h') => self.cursor = None,
                _ => {
                    let height = rows.saturating_sub(2).max(1);
                    self.move_to(
                        scroll_by(cursor, key, self.patches.len().saturating_add(height), rows),
                        rows,
                    );
                }
            }
        } else {
            match key {
                Key::Char('f') => self.move_to(self.focus, rows),
                Key::Char(']') if self.focus < self.patches.len() => self.choose(self.focus + 1),
                Key::Char('[') if self.focus > 1 => self.choose(self.focus - 1),
                Key::Esc | Key::Left | Key::Char('h') if self.focus != 0 => {
                    self.move_to(self.focus, rows)
                }
                _ => return None,
            }
        }
        Some(was_focused && !self.focused())
    }
}

impl Patch {
    fn label<'a>(&self, doc: &'a Document) -> &'a str {
        let header = doc
            .text
            .get(self.bytes.start..self.bytes.end)
            .and_then(|s| s.lines().next())
            .and_then(|s| s.strip_prefix("diff --git "))
            .unwrap_or_default();
        // Collapse identical a/ and b/ paths, even with spaces. Keep both
        // sides of renames and unusual quoting exactly as Git displayed them.
        let mid = header.len() / 2;
        if let Some(left) = header.get(..mid).and_then(|s| s.strip_prefix("a/")) {
            if header.get(mid..).and_then(|s| s.strip_prefix(" b/")) == Some(left) {
                return left;
            }
        }
        header
    }
}

// A colon cannot occur in a Git ref. Bind every clickable row to the
// document the window painted, even across a concurrent fetch.
fn pick(frame: &mut Frame, id: u64, target: impl std::fmt::Display) {
    let mut buf = [0; 64];
    if let Ok(tag) = td_alloc::format_into(&mut buf, format_args!(":files:{id}:{target}")) {
        frame.pick(tag);
    }
}

impl Reviewing {
    pub(super) fn file_pick(&mut self, tag: &str, rows: usize) -> Option<bool> {
        let (id, target) = tag.strip_prefix(":files:")?.split_once(':')?;
        if id.parse::<u64>().ok()? != self.document.id {
            return None;
        }
        if self.files.cursor.is_some() {
            let index = target.parse::<usize>().ok()?;
            if index > self.files.patches.len() {
                return None;
            }
            self.files.choose(index);
            Some(index == 0)
        } else if target == "open" {
            self.files.move_to(self.files.focus, rows);
            Some(false)
        } else {
            None
        }
    }
}

impl App {
    fn file_footer(&self, f: &mut Frame, keys: &str) {
        let mut buf = [0; 256];
        self.footer(
            f,
            td_alloc::format_into(&mut buf, format_args!(" {KEYS_HINT} · {keys}"))
                .unwrap_or(KEYS_HINT),
        );
    }

    pub(super) fn render_files(&self, f: &mut Frame, review: &Reviewing) {
        let doc = &review.document;
        let files = &review.files;
        let n = files.patches.len();
        let mut buf = [0; 2048];
        if let Some(cursor) = files.cursor {
            self.title(
                f,
                td_alloc::format_into(
                    &mut buf,
                    format_args!(" Changed files ({n})   {}", review.refname),
                )
                .unwrap_or(" Changed files"),
            );
            let height = f.rows.saturating_sub(2);
            let top = scroll_top(
                cursor,
                files.top.min((n + 1).saturating_sub(height)),
                height,
            );
            f.scrollbar(height, n + 1, top);
            for i in (top..=n).take(height) {
                let style = if cursor == i {
                    Style::PLAIN.with_invert()
                } else if i == 0 {
                    Style::fg(CYAN).with_bold()
                } else {
                    Style::PLAIN
                };
                pick(f, doc.id, i);
                if i == 0 {
                    f.push_text(
                        "   All files   ·   commits, summary and complete diff",
                        style,
                    );
                } else if let Some(p) = files.patches.get(i - 1) {
                    let name = p.label(doc);
                    let line = td_alloc::format_into(
                        &mut buf,
                        format_args!(" {i:>3}   +{:<5} -{:<5}  {name}", p.added, p.removed),
                    )
                    .unwrap_or(name);
                    f.push_text(line, style);
                }
            }
            self.file_footer(f, "j/k move · Return open · a All files · Esc cancel");
            return;
        }
        if self.prompt.is_none() {
            pick(f, doc.id, "open");
        }
        let selected = files.selected();
        let (title, footer, range) = if let Some(p) = selected {
            let name = p.label(doc);
            (
                td_alloc::format_into(
                    &mut buf,
                    format_args!(" [f] Files   {}/{n}   {name}", files.focus),
                )
                .unwrap_or(name),
                "[ ] previous/next · a All files · Esc files · q branches",
                p.bytes.start..p.bytes.end,
            )
        } else {
            (
                td_alloc::format_into(
                    &mut buf,
                    format_args!(
                        " review  [f] All files ({n})   {} vs {}",
                        review.refname, self.base
                    ),
                )
                .unwrap_or(" [f] All files"),
                "f files · j/k scroll · C-c copy · s squash · r rebase now · q back",
                0..doc.text.len(),
            )
        };
        self.title(f, title);
        f.pane(
            f.rows.saturating_sub(2),
            Arc::clone(doc),
            self.prompt.is_none(),
            range,
        );
        self.file_footer(f, footer);
    }
}
