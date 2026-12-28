//! The files of a change: the list that a page of the change shows, and the
//! way from one file's own page to the next.
use super::*;
use lines::File;
use stat::Stat;

/// On a file's page `[` and `]` follow its links to the previous and the
/// next file, as in td-review.
pub(super) const KEYS: &str = include_str!("files.js");

// A page has room for more than its list, and a browser for all of it.
pub(super) const LIST: usize = 1 << 20;

/// The list as far as it is written: a row per changed file, below the name
/// of its folder, then Git's --stat totals.
#[derive(Default)]
pub(super) struct List<'a> {
    folder: Option<&'a [u8]>,
    totals: stat::Totals,
    left: usize,
    next: Option<File>,
}

impl<'a> List<'a> {
    /// A file with what happened to it, linking its page. `from` is the path
    /// that a rename moved it from. `status` says what became of it.
    pub(super) fn row(
        &mut self,
        page: &mut Page<'_, impl Reservations>,
        file: File,
        change: &Change<'a>,
        from: Option<&[u8]>,
        stat: Stat,
    ) -> Render {
        self.totals.add(stat);
        if self.left > 0 || page.body.len() >= LIST {
            self.next.get_or_insert(file);
            self.left += 1;
            return Ok(());
        }
        let cut = change.path.iter().rposition(|b| *b == b'/');
        let (folder, name) = change
            .path
            .split_at_checked(cut.map_or(0, |i| i + 1))
            .ok_or(Error::Index)?;
        if self.folder.is_none() {
            page.text("<ul class=\"files\">")?;
        }
        if self.folder.unwrap_or_default() != folder {
            page.text("<li class=\"folder\">")?;
            if folder.is_empty() {
                page.text("Top folder")?;
            } else {
                page.text("<bdi>")?;
                page.review_text(folder, false)?;
                page.text("</bdi>")?;
            }
            page.text("</li>")?;
        }
        self.folder = Some(folder);
        let status = if from.is_some() {
            "Renamed"
        } else {
            change.status
        };
        page.markup(format_args!(
            "<li id=\"f{}\"><a href=\"{file}\"><span><bdi>",
            file.number()
        ))?;
        page.review_text(name, false)?;
        page.text("</bdi>")?;
        if let Some(from) = from {
            page.text(" <small>from <bdi>")?;
            page.review_text(from, false)?;
            page.text("</bdi></small>")?;
        }
        if change.typed() {
            page.text(" <small>")?;
            change.describe(page, status)?;
            page.text("</small>")?;
        }
        page.text("</span> ")?;
        stat::badge(page, status, stat)?;
        page.text("</a></li>")
    }

    /// The totals, which count every file.
    pub(super) fn end(self, page: &mut Page<'_, impl Reservations>) -> Render {
        if self.folder.is_some() {
            page.text("</ul>")?;
        }
        if let Some(next) = self.next {
            let left = self.left;
            let s = if left == 1 { "" } else { "s" };
            page.markup(format_args!(
                "<p class=\"cut\">{left} more file{s} would make this page too long. <a href=\"{next}\">Go on with the first of them</a>, which leads to the next.</p>"
            ))?;
        }
        if self.totals.files == 0 {
            return page.text("<p>No file changes.</p>");
        }
        self.totals.show(page)
    }
}

/// Above a page's branch and state. A file's page keeps them small, so that
/// the first screen of a phone shows lines.
pub(super) fn head(one: bool) -> &'static str {
    if one {
        r#"<div class="row one"><h1>"#
    } else {
        r#"<div class="row"><h1>"#
    }
}

/// Where a file is among those of its list.
#[derive(Clone, Copy)]
pub(super) struct Place {
    pub(super) file: File,
    pub(super) at: usize,
    pub(super) of: usize,
    pub(super) before: Option<usize>,
    pub(super) after: Option<usize>,
}

impl Place {
    /// Begin the line below a file's path, which the caller ends.
    pub(super) fn about(&self, page: &mut Page<'_, impl Reservations>) -> Render {
        page.markup(format_args!(
            "<p class=\"about\">{} of {} · ",
            self.at, self.of
        ))
    }

    /// The way to the files beside this one and to its row in the list. An
    /// empty place keeps the others where they are, so that a thumb that
    /// goes on from file to file never meets another link.
    pub(super) fn bar(&self, page: &mut Page<'_, impl Reservations>) -> Render {
        let step = |page: &mut Page<'_, _>, to: Option<usize>, rel, words| match to {
            Some(to) => page.markup(format_args!(
                "<a rel=\"{rel}\" href=\"{}\">{words} file</a>",
                self.file.beside(to)
            )),
            None => page.text("<span></span>"),
        };
        page.text("<nav class=\"bar\" aria-label=\"Files\">")?;
        step(page, self.before, "prev", "Previous")?;
        let (at, of) = (self.at, self.of);
        match self.file {
            File::In { of, step: 0, file } => {
                page.markup(format_args!("<a href=\"?{of}#f{file}\">"))?;
            }
            File::In { of, step, file } => {
                page.markup(format_args!("<a href=\"?{of}&amp;commit={step}#f{file}\">"))?;
            }
            File::Since { key, file } => {
                page.markup(format_args!("<a href=\"?since={key}#f{file}\">"))?;
            }
        }
        page.markup(format_args!("All files <small>{at} of {of}</small></a>"))?;
        step(page, self.after, "next", "Next")?;
        page.text("</nav>")
    }
}
