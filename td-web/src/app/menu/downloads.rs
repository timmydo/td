//! Download status belongs to the window, independent of the current tab.
use super::*;

#[derive(Default)]
pub(in crate::app) struct Downloads {
    recent: [Line; 8],
}

#[derive(Clone, Copy)]
struct Line([u8; 192]);

impl Default for Line {
    fn default() -> Self {
        Self([0; 192])
    }
}

impl Line {
    fn text(&self) -> &str {
        core::str::from_utf8(&self.0)
            .unwrap_or_default()
            .trim_end_matches('\0')
    }
}

impl Downloads {
    pub(in crate::app) fn record(&mut self, message: &str) {
        self.recent.rotate_right(1);
        if let Some(slot) = self.recent.first_mut() {
            *slot = Line::default();
            let mut dst = slot.0.as_mut_slice();
            for c in message.chars().filter(|c| !c.is_control()) {
                let mut buf = [0u8; 4];
                let text = c.encode_utf8(&mut buf);
                if text.len() > dst.len() || dst.write_all(text.as_bytes()).is_err() {
                    break;
                }
            }
        }
    }

    fn entries(&self) -> impl Iterator<Item = &str> {
        self.recent
            .iter()
            .map(Line::text)
            .take_while(|s| !s.is_empty())
    }
}

/// A save's row, by its number (`Saving::number`).
const CANCEL: &[&str] = &[
    "Cancel download 1",
    "Cancel download 2",
    "Cancel download 3",
    "Cancel download 4",
];
const _: () = assert!(CANCEL.len() == MAX_SAVES);
const ROWS: usize = MAX_SAVES + 2;

impl App {
    /// The list's commands and how many there are.
    fn download_rows(&self) -> ([Node<'static, Command>; ROWS], usize) {
        let mut rows = [(); ROWS].map(|()| row("Close", "Esc", true, Command::Dismiss));
        let mut count = 0;
        let mut add = |node| {
            if let Some(slot) = rows.get_mut(count) {
                *slot = node;
                count += 1;
            }
        };
        for job in self.saving.iter().filter(|job| job.visible) {
            let at = job.number.saturating_sub(1);
            let label = CANCEL.get(at).copied().unwrap_or("Cancel download");
            add(row(label, "", job.open(), Command::Cancel(job.id)));
        }
        add(row(
            "Clear download list",
            "",
            self.downloads.entries().next().is_some(),
            Command::ClearDownloads,
        ));
        add(row("Close", "Esc", true, Command::Dismiss));
        (rows, count)
    }

    pub(in crate::app) fn open_downloads(&mut self) {
        self.settle_save();
        let (mut rows, count) = self.download_rows();
        self.details_menu(
            rows.get_mut(..count).unwrap_or_default(),
            Details::Downloads,
        );
    }

    /// The open list's rows as they stand now. They keep their places: a
    /// save that ended leaves its row, disabled, so that a key pressed
    /// just then cancels no other.
    pub(in crate::app) fn update_downloads(&mut self) {
        let Some(menu) = self
            .menu
            .as_mut()
            .filter(|m| matches!(m.target, MenuFor::Details(Details::Downloads)))
        else {
            return;
        };
        let mut rows = [(); ROWS].map(|()| row("Close", "Esc", true, Command::Dismiss));
        let mut count = 0;
        let mut changed = false;
        for (slot, node) in rows
            .iter_mut()
            .zip((0..).map_while(|i| menu.panel.model().node(i)))
        {
            *slot = *node;
            slot.row.enabled = match node.item {
                Item::Action(Command::Cancel(id)) => {
                    self.saving.iter().any(|job| job.id == id && job.open())
                }
                Item::Action(Command::ClearDownloads) => self.downloads.entries().next().is_some(),
                _ => node.row.enabled,
            };
            changed |= slot.row.enabled != node.row.enabled;
            count += 1;
        }
        if !changed {
            return;
        }
        self.redraw = true;
        let rows = rows.get(..count).unwrap_or_default();
        if Model::new_in(Kind::Context, (), rows, &self.window_budget)
            .and_then(|model| menu.panel.refresh(model))
            .is_err()
        {
            self.menu = None;
            self.refresh_hover();
        }
    }

    pub(super) fn download_details(&self, canvas: &mut dyn Canvas, header: Rect) {
        let mut buffers = [[0u8; 160]; MAX_SAVES];
        let shown = || self.saving.iter().filter(|job| job.visible);
        let hidden = self.saving.is_some() && shown().next().is_none();
        let status = if hidden {
            Some("Finishing an earlier download")
        } else if self.saving.is_some() {
            None
        } else if self.downloads.entries().next().is_none() {
            Some("No downloads")
        } else {
            Some("Recent downloads")
        };
        let jobs = shown().zip(buffers.iter_mut()).flat_map(|(job, buffer)| {
            let mut detail = [0u8; 144];
            let detail = job.state.detail(&mut detail);
            let line = td_alloc::format_into(buffer, format_args!("{}. {detail}", job.number));
            [line.unwrap_or("Saving file"), job.source.text()]
        });
        self.paint_details(
            canvas,
            header,
            status
                .into_iter()
                .chain(jobs)
                .chain(self.downloads.entries()),
        );
    }
}

pub(in crate::app) struct Source(Line);
impl Source {
    pub(in crate::app) fn new(url: &Url, columns: usize) -> Self {
        let mut line = Line::default();
        let shown = shown::bare(url, columns.min(MAX_SAVED_URL));
        let _ = td_alloc::format_into(&mut line.0, format_args!("{shown}"));
        Self(line)
    }
    fn text(&self) -> &str {
        self.0.text()
    }
}
