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

impl App {
    fn download_rows(&self) -> [Node<'static, Command>; 3] {
        let fetching = self
            .saving
            .as_ref()
            .is_some_and(|s| s.visible && s.state.phase.load(Ordering::SeqCst) == FETCHING);
        [
            row("Cancel download", "", fetching, Command::Cancel),
            row(
                "Clear download list",
                "",
                self.downloads.entries().next().is_some(),
                Command::ClearDownloads,
            ),
            row("Close", "Esc", true, Command::Dismiss),
        ]
    }

    pub(in crate::app) fn open_downloads(&mut self) {
        self.settle_save();
        self.details_menu(&mut self.download_rows(), Details::Downloads);
    }

    pub(in crate::app) fn update_downloads(&mut self) {
        if !matches!(
            self.menu.as_ref().and_then(|m| m.details.as_ref()),
            Some(Details::Downloads)
        ) {
            return;
        }
        // Byte progress is visible only here, after fetching.
        self.redraw |= self
            .saving
            .as_ref()
            .is_some_and(|job| job.visible && job.state.phase.load(Ordering::SeqCst) != FETCHING);
        let rows = self.download_rows();
        let Some(menu) = self.menu.as_mut() else {
            return;
        };
        if rows.iter().enumerate().all(|(i, r)| {
            menu.panel
                .model()
                .node(i)
                .is_some_and(|n| n.row.enabled == r.row.enabled)
        }) {
            return;
        }
        self.redraw = true;
        if Model::new_in(Kind::Context, (), &rows, &self.window_budget)
            .and_then(|model| menu.panel.refresh(model))
            .is_err()
        {
            self.menu = None;
            self.refresh_hover();
        }
    }

    pub(super) fn download_details(&self, canvas: &mut dyn Canvas, header: Rect) {
        let mut buffer = [0u8; 144];
        let status = match &self.saving {
            Some(job) if !job.visible => "Finishing an earlier download",
            Some(job) if job.state.phase.load(Ordering::SeqCst) == FETCHING => {
                "Fetching from server"
            }
            Some(job) => {
                let written = job.state.written.load(Ordering::Acquire);
                let total = job.state.total.load(Ordering::Acquire);
                if written == usize::MAX {
                    "Preparing file"
                } else if written == total {
                    "Syncing file"
                } else {
                    td_alloc::format_into(
                        &mut buffer,
                        format_args!("Writing {written} of {total} bytes"),
                    )
                    .unwrap_or("Writing file")
                }
            }
            None if self.downloads.entries().next().is_none() => "No downloads",
            None => "Recent downloads",
        };
        let source = self
            .saving
            .as_ref()
            .filter(|s| s.visible)
            .map(|s| s.source.text());
        self.paint_details(
            canvas,
            header,
            std::iter::once(status)
                .chain(source)
                .chain(self.downloads.entries()),
        );
    }
}

pub(in crate::app) struct Source(Line);
impl Source {
    pub(in crate::app) fn new(url: &Url) -> Self {
        let mut line = Line::default();
        let _ = td_alloc::format_into(&mut line.0, format_args!("{}", short(url)));
        Self(line)
    }
    fn text(&self) -> &str {
        self.0.text()
    }
}
