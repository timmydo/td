//! Only replay output selects paths and object IDs.
use super::*;
use crate::html::MAX_PAGE;
use stat::Stat;
use td_git::object::{Commit, Committer};

#[derive(Clone, Copy)]
pub(super) struct FileChoice {
    pub(super) step: usize,
    pub(super) file: usize,
}

/// What a PR query selects: the PR page, one commit's page or one
/// file's page.
#[derive(Clone, Copy)]
pub(super) enum View {
    Pr,
    Commit(usize),
    File(FileChoice),
}

pub(super) fn parse(query: &str) -> Result<([u8; 32], View), Failure> {
    let tail = query.strip_prefix("pr=").ok_or(Failure::Usage)?;
    let number = |s: &str| usize::try_from(revision_number(s)?).map_err(|_| Failure::Usage);
    let (token, view) = if let Some((id, s)) = tail.split_once("&step=") {
        let (step, file) = s.split_once("&file=").ok_or(Failure::Usage)?;
        let step = usize::try_from(previous_number(step)?).map_err(|_| Failure::Usage)?;
        let file = number(file)?;
        (id, View::File(FileChoice { step, file }))
    } else if let Some((id, n)) = tail.split_once("&commit=") {
        (id, View::Commit(number(n)?))
    } else {
        (tail, View::Pr)
    };
    Ok((checks::digest(token)?, view))
}

impl<A: Reservations> Page<'_, A> {
    pub(super) fn review_text(&mut self, bytes: &[u8], source: bool) -> Render {
        for (i, part) in bytes.split(|&b| b == b'\r').enumerate() {
            if i != 0 {
                self.text("<em>U+000D</em>")?;
            }
            self.review_part(part, source)?;
        }
        Ok(())
    }

    fn review_part(&mut self, bytes: &[u8], source: bool) -> Render {
        let Ok(text) = std::str::from_utf8(bytes) else {
            return self.escape(bytes, source);
        };
        let mut start = 0;
        for (i, c) in text.char_indices() {
            if matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            {
                self.escape(bytes.get(start..i).ok_or(Error::Limit)?, source)?;
                self.markup(format_args!("<em>U+{:04X}</em>", c as u32))?;
                start = i + c.len_utf8();
            }
        }
        self.escape(bytes.get(start..).ok_or(Error::Limit)?, source)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::repository::integrate) struct Side<'a> {
    pub(in crate::repository::integrate) mode: &'a str,
    pub(in crate::repository::integrate) id: &'a str,
}
impl Side<'_> {
    /// The blob this side names. An absent side or a submodule has none.
    fn blob(&self, format: Format) -> Result<Option<Id>, Failure> {
        match self.mode {
            "000000" | "160000" => Ok(None),
            "100644" | "100755" | "120000" => {
                Ok(Some(Id::from_hex(format, self.id).ok_or_else(invalid)?))
            }
            _ => Err(invalid().into()),
        }
    }

    fn read<A: Reservations>(
        &self,
        format: Format,
        first: &mut Reader<'_, A>,
        second: &mut Reader<'_, A>,
    ) -> Result<Vec<u8>, Failure> {
        let Some(id) = self.blob(format)? else {
            return Ok(Vec::new());
        };
        match first.read_blob(id) {
            Err(Error::Missing) => Ok(second.read_blob(id)?),
            other => Ok(other?),
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::repository::integrate) struct Change<'a> {
    pub(in crate::repository::integrate) old: Side<'a>,
    pub(in crate::repository::integrate) new: Side<'a>,
    pub(in crate::repository::integrate) path: &'a [u8],
    pub(super) status: &'static str,
}

impl<'a> Change<'a> {
    pub(in crate::repository::integrate) fn parse(
        header: &'a [u8],
        path: &'a [u8],
    ) -> Result<Self, Failure> {
        let header = std::str::from_utf8(header)
            .map_err(|_| invalid())?
            .strip_prefix(':')
            .ok_or_else(invalid)?;
        let mut parts = header.split(' ');
        let (Some(from), Some(to), Some(a), Some(b), Some(status), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(invalid().into());
        };
        let status = match status {
            "A" => "Added",
            "D" => "Deleted",
            "T" => "Type changed",
            "M" => "Modified",
            _ => return Err(invalid().into()),
        };
        Ok(Self {
            old: Side { mode: from, id: a },
            new: Side { mode: to, id: b },
            status,
            path,
        })
    }

    /// The change from one state of a file to another.
    pub(super) fn between(path: &'a [u8], old: Side<'a>, new: Side<'a>) -> Self {
        let status = match (old.mode, new.mode) {
            ("000000", _) => "Added",
            (_, "000000") => "Deleted",
            _ => "Modified",
        };
        Self {
            old,
            new,
            path,
            status,
        }
    }

    /// Whether the change involves a file type other than a regular file.
    pub(super) fn typed(&self) -> bool {
        !matches!(
            (self.old.mode, self.new.mode),
            ("000000" | "100644", "100644") | ("100644", "000000")
        )
    }

    pub(super) fn describe(&self, page: &mut Page<'_, impl Reservations>, status: &str) -> Render {
        page.text(status)?;
        let kind = |mode| match mode {
            "100644" => "regular file",
            "100755" => "executable",
            "120000" => "symlink",
            "160000" => "submodule",
            _ => "unknown type",
        };
        match (self.old.mode, self.new.mode) {
            ("000000" | "100644", "100644") | ("100644", "000000") => Ok(()),
            ("000000", mode) | (mode, "000000") => page.markup(format_args!(" · {}", kind(mode))),
            (a, b) if a == b => page.markup(format_args!(" · {}", kind(b))),
            (a, b) => page.markup(format_args!(" · {} → {}", kind(a), kind(b))),
        }
    }

    fn preview<A: Reservations>(
        &self,
        page: &mut Page<'_, A>,
        format: Format,
        topic: &mut Reader<'_, A>,
        onto: &mut Reader<'_, A>,
    ) -> Result<bool, Failure> {
        page.text("<h2><bdi>")?;
        page.review_text(self.path, false)?;
        page.text("</bdi></h2><p>")?;
        self.describe(page, self.status)?;
        page.text("</p>")?;
        let module = self.old.mode == "160000" || self.new.mode == "160000";
        if !module {
            page.text("<details><summary>File details</summary>")?;
        }
        page.markup(format_args!("<dl><dt>Before &middot; {}</dt><dd><code>{}</code></dd><dt>After &middot; {}</dt><dd><code>{}</code></dd></dl>",self.old.mode,self.old.id,self.new.mode,self.new.id))?;
        if !module {
            page.text("</details>")?;
        }
        if module {
            page.text("<p>Submodule references are shown by ID only.</p>")?;
            if [self.old.mode, self.new.mode]
                .into_iter()
                .all(|m| matches!(m, "000000" | "160000"))
            {
                return Ok(false);
            }
        } else if self.old.id == self.new.id {
            page.text("<p>No content change.</p>")?;
            return Ok(false);
        }
        let old = self.old.read(format, onto, topic)?;
        let new = self.new.read(format, topic, onto)?;
        Ok(lines::show(page, &old, &new)? && self.path.len() <= feedback::PATH_LIMIT)
    }

    /// Both sides' submodule IDs, when either side is one: they are the
    /// change. Says whether it wrote them.
    pub(super) fn submodule(&self, page: &mut Page<'_, impl Reservations>) -> Result<bool, Error> {
        if self.old.mode != "160000" && self.new.mode != "160000" {
            return Ok(false);
        }
        let id = |side: Side<'a>| -> &'a str {
            if side.mode == "160000" {
                side.id
            } else {
                "none"
            }
        };
        page.markup(format_args!(
            "<p>Submodule <code>{}</code> → <code>{}</code></p>",
            id(self.old),
            id(self.new)
        ))?;
        Ok(true)
    }

    /// The change in context, as a section of a full diff shows it.
    fn hunks<A: Reservations>(
        &self,
        page: &mut Page<'_, A>,
        format: Format,
        source: &mut impl Source,
        budget: &mut stat::PageBudget,
        file: usize,
    ) -> Result<(), Failure> {
        let (old, new) = (self.old.blob(format)?, self.new.blob(format)?);
        if self.submodule(page)? {
            if old.is_none() && new.is_none() {
                return Ok(());
            }
        } else if self.old.id == self.new.id {
            return Ok(page.text("<p>No content change.</p>")?);
        }
        if !budget.open() {
            return Ok(page.text(SPENT)?);
        }
        const LIMITS: &str = "<p>Over the repository reader's limits. Use the CLI.</p>";
        let Some(old) = fetch(source, budget, old, false)? else {
            return Ok(page.text(LIMITS)?);
        };
        let Some(new) = fetch(source, budget, new, true)? else {
            return Ok(page.text(LIMITS)?);
        };
        Ok(lines::hunks(page, &old, &new, budget, file)?)
    }
}

/// What a full diff says of a file it no longer compares.
pub(super) const SPENT: &str =
    "<p>Not shown: this page's comparison budget is spent. Its file page shows it.</p>";

/// Read a blob a page compares, charged to its budget. A read that
/// reaches the repository reader's own work limits closes the budget
/// and yields nothing. A side without a blob reads as empty.
fn fetch(
    source: &mut impl Source,
    budget: &mut stat::PageBudget,
    id: Option<Id>,
    new: bool,
) -> Result<Option<Vec<u8>>, Failure> {
    let Some(id) = id else {
        return Ok(Some(Vec::new()));
    };
    match source.blob(id, new) {
        Ok(bytes) => {
            budget.charge(bytes.len());
            Ok(Some(bytes))
        }
        Err(Failure::Pack(Error::Limit | Error::Exceeds(_))) => {
            budget.close();
            Ok(None)
        }
        Err(other) => Err(other),
    }
}

pub(in crate::repository::integrate) fn field<'a>(
    input: &mut &'a [u8],
) -> Result<&'a [u8], Failure> {
    let n = input.iter().position(|c| *c == 0).ok_or_else(invalid)?;
    let item = input.get(..n).ok_or_else(invalid)?;
    *input = input.get(n + 1..).ok_or_else(invalid)?;
    Ok(item)
}

/// The selected record of one diff, its exact rename partner if any,
/// and whether a later record follows.
fn select<'a>(
    admission: &impl Reservations,
    format: Format,
    raw: &mut &'a [u8],
    choice: FileChoice,
) -> Result<(Change<'a>, Option<Change<'a>>, bool), Failure> {
    let listing = Listing::read(admission, format, raw)?;
    let i = choice.file.checked_sub(1).ok_or(Failure::Usage)?;
    let change = *listing.records.get(i).ok_or(Failure::Usage)?;
    let partner = match listing.partner.get(i).copied().flatten() {
        Some(j) => Some(*listing.records.get(j).ok_or_else(invalid)?),
        None => None,
    };
    Ok((change, partner, choice.file < listing.records.len()))
}

/// Both file pages of an exact rename show the move, which agrees
/// with the section's +0 −0 and takes no line comments.
fn renamed(
    page: &mut Page<'_, impl Reservations>,
    change: Change<'_>,
    other: Change<'_>,
) -> Render {
    let (from, to) = if change.status == "Added" {
        (other, change)
    } else {
        (change, other)
    };
    page.text("<h2><bdi>")?;
    page.review_text(from.path, false)?;
    page.text("</bdi> → <bdi>")?;
    page.review_text(to.path, false)?;
    page.text("</bdi></h2><p>")?;
    to.describe(page, "Renamed")?;
    page.markup(format_args!(
        "</p><details><summary>File details</summary><dl><dt>Mode</dt><dd><code>{}</code></dd><dt>Blob</dt><dd><code>{}</code></dd></dl></details>",
        to.new.mode, to.new.id
    ))?;
    page.text("<p>No content change.</p>")
}

// Pair exact renames only in a diff of at most this many records.
const RENAME_LIMIT: usize = 4096;
// Once the page holds this much, file sections give way to one line.
const SECTIONS_PAGE: usize = 1 << 20;

/// Where counting reads blobs.
trait Source {
    /// Read a blob, first from the closure of the side naming it.
    fn blob(&mut self, id: Id, new: bool) -> Result<Vec<u8>, Failure>;
}

/// The two pinned closures.
struct Closures<'r, 't, 'o, A> {
    topic: &'r mut Reader<'t, A>,
    onto: &'r mut Reader<'o, A>,
}

impl<A: Reservations> Source for Closures<'_, '_, '_, A> {
    fn blob(&mut self, id: Id, new: bool) -> Result<Vec<u8>, Failure> {
        let first = if new {
            self.topic.read_blob(id)
        } else {
            self.onto.read_blob(id)
        };
        match first {
            Err(Error::Missing) if new => Ok(self.onto.read_blob(id)?),
            Err(Error::Missing) => Ok(self.topic.read_blob(id)?),
            other => Ok(other?),
        }
    }
}

/// Counts one page's files under its budget.
struct Counter<S> {
    format: Format,
    source: S,
    budget: stat::PageBudget,
}

impl<S: Source> Counter<S> {
    fn new(format: Format, source: S, budget: stat::PageBudget) -> Self {
        Self {
            format,
            source,
            budget,
        }
    }

    fn measure(
        &mut self,
        admission: &impl Reservations,
        change: &Change<'_>,
    ) -> Result<Stat, Failure> {
        let (old, new) = (change.old.blob(self.format)?, change.new.blob(self.format)?);
        if old.is_none() && new.is_none() {
            return Ok(Stat::Submodule);
        }
        if change.old.id == change.new.id {
            return Ok(Stat::Lines {
                added: 0,
                removed: 0,
            });
        }
        if !self.budget.open() {
            return Ok(Stat::Uncounted);
        }
        let Some(old) = fetch(&mut self.source, &mut self.budget, old, false)? else {
            return Ok(Stat::Large);
        };
        let Some(new) = fetch(&mut self.source, &mut self.budget, new, true)? else {
            return Ok(Stat::Large);
        };
        Ok(lines::count(admission, &old, &new, &mut self.budget)?)
    }
}

/// One diff's records in raw order, with exact renames paired and
/// each shown entry's stat.
struct Listing<'a> {
    records: Vec<Change<'a>>,
    partner: Vec<Option<usize>>,
    stats: Vec<Stat>,
}

#[derive(Clone, Copy)]
struct Entry<'a> {
    file: usize,
    change: Change<'a>,
    from: Option<(usize, Change<'a>)>,
    stat: Stat,
}

impl<'a> Listing<'a> {
    fn read<A: Reservations>(
        admission: &A,
        format: Format,
        raw: &mut &'a [u8],
    ) -> Result<Self, Failure> {
        let mut records = Vec::new();
        while raw.starts_with(b":") {
            let change = Change::parse(field(raw)?, field(raw)?)?;
            td_alloc::push_in(admission, &mut records, change).map_err(Error::from)?;
        }
        let mut partner = Vec::new();
        td_alloc::resize_in(admission, &mut partner, records.len(), None).map_err(Error::from)?;
        if records.len() <= RENAME_LIMIT {
            renames(admission, format, &records, &mut partner)?;
        }
        let mut stats = Vec::new();
        td_alloc::resize_in(admission, &mut stats, records.len(), Stat::Uncounted)
            .map_err(Error::from)?;
        Ok(Self {
            records,
            partner,
            stats,
        })
    }

    fn entry(&self, i: usize) -> Option<Entry<'a>> {
        let change = *self.records.get(i)?;
        let partner = self.partner.get(i).copied().flatten();
        if partner.is_some() && change.status == "Deleted" {
            return None;
        }
        let from = match partner {
            Some(j) => Some((j + 1, *self.records.get(j)?)),
            None => None,
        };
        Some(Entry {
            file: i + 1,
            change,
            from,
            stat: self.stats.get(i).copied()?,
        })
    }

    fn entries(&self) -> impl Iterator<Item = Entry<'a>> + '_ {
        (0..self.records.len()).filter_map(|i| self.entry(i))
    }

    /// Count lines in raw order until the page budget closes.
    fn measure<S: Source>(
        &mut self,
        admission: &impl Reservations,
        counter: &mut Counter<S>,
    ) -> Result<(), Failure> {
        for i in 0..self.records.len() {
            let Some(entry) = self.entry(i) else {
                continue;
            };
            // An exact rename keeps the same blob.
            let stat = if entry.from.is_some() {
                Stat::Lines {
                    added: 0,
                    removed: 0,
                }
            } else {
                counter.measure(admission, &entry.change)?
            };
            *self.stats.get_mut(i).ok_or_else(invalid)? = stat;
        }
        Ok(())
    }
}

/// Pair each added path with an unpaired deleted path of the same
/// blob and mode, in raw order, as Git's exact rename detection does.
/// Empty blobs and submodules are never paired.
fn renames(
    admission: &impl Reservations,
    format: Format,
    records: &[Change<'_>],
    partner: &mut [Option<usize>],
) -> Result<(), Failure> {
    let empty = crate::hash(format, b"blob 0\0");
    let movable = |side: &Side<'_>| {
        matches!(side.mode, "100644" | "100755" | "120000")
            && Id::from_hex(format, side.id) != Some(empty)
    };
    let mut sources = Vec::new();
    for (i, change) in records.iter().enumerate() {
        if change.status == "Deleted" && movable(&change.old) {
            td_alloc::push_in(admission, &mut sources, i).map_err(Error::from)?;
        }
    }
    let key = |i: usize| records.get(i).map(|c| (c.old.id, c.old.mode));
    sources.sort_unstable_by_key(|&i| (key(i), i));
    for (i, change) in records.iter().enumerate() {
        if change.status != "Added" || !movable(&change.new) {
            continue;
        }
        let wanted = Some((change.new.id, change.new.mode));
        let start = sources.partition_point(|&j| key(j) < wanted);
        let found = sources
            .get(start..)
            .unwrap_or_default()
            .iter()
            .take_while(|&&j| key(j) == wanted)
            .find(|&&j| partner.get(j).is_some_and(Option::is_none))
            .copied();
        if let Some(j) = found {
            *partner.get_mut(j).ok_or_else(invalid)? = Some(i);
            *partner.get_mut(i).ok_or_else(invalid)? = Some(j);
        }
    }
    Ok(())
}

// The summary links this many commit subjects; later ones are one link.
const SERIES_LINKS: usize = 200;
// Subject excerpts take at most this many raw and escaped bytes.
const SUBJECT_BYTES: usize = 96;
const SUBJECT_ESCAPED: usize = 256;
// The rest of the messages: raw bytes of one, and escaped bytes of all.
const MESSAGE_BYTES: usize = 16 << 10;
const MESSAGES_ESCAPED: usize = 128 << 10;

/// A commit's subject, or words for one that is blank or no text.
pub(super) fn subject(line: Option<&str>) -> &str {
    line.filter(|s| !s.trim().is_empty())
        .unwrap_or("(no text subject)")
}

/// Escape text up to a raw and an escaped bound, ending it with an
/// ellipsis and answering true where either cuts it. Markers for CR and
/// directional controls take 15 bytes each, so the escaped bound is what
/// keeps the output small.
fn clip(
    page: &mut Page<'_, impl Reservations>,
    text: &str,
    raw: usize,
    escaped: usize,
    source: bool,
) -> Result<bool, Error> {
    let start = page.body.len();
    let n = text.floor_char_boundary(raw);
    let mut buf = [0; 4];
    for c in text.get(..n).ok_or(Error::Limit)?.chars() {
        let mark = page.body.len();
        page.review_text(c.encode_utf8(&mut buf).as_bytes(), source)?;
        if page.body.len() - start > escaped {
            page.body.truncate(mark);
            page.text("…")?;
            return Ok(true);
        }
    }
    if n < text.len() {
        page.text("…")?;
    }
    Ok(n < text.len())
}

/// A subject excerpt, small enough for a row, and whether it was cut.
pub(super) fn excerpt(
    page: &mut Page<'_, impl Reservations>,
    subject: &str,
) -> Result<bool, Error> {
    clip(page, subject, SUBJECT_BYTES, SUBJECT_ESCAPED, false)
}

/// A message below its subject, open where it is the PR's only one. What
/// the bounds leave out is on the commit's page, which the row links.
fn rest(
    page: &mut Page<'_, impl Reservations>,
    rest: &str,
    open: bool,
    room: &mut usize,
) -> Render {
    let rest = rest.trim_matches('\n');
    if rest.trim().is_empty() {
        return Ok(());
    }
    if *room == 0 {
        return page.text("<p>The full message is on the commit's page.</p>");
    }
    page.markup(format_args!(
        "<details{}><summary>Full message</summary><pre class=\"commit\"><span>",
        if open { " open" } else { "" }
    ))?;
    let start = page.body.len();
    let cut = clip(page, rest, MESSAGE_BYTES, *room, true)?;
    // Too little left for a message ends the room, as one it cut does, so
    // the messages shown are the first ones.
    let left = room.saturating_sub(page.body.len() - start);
    *room = if left < 1 << 10 { 0 } else { left };
    page.text(if cut {
        "</span></pre><p>The rest is on the commit's page.</p></details>"
    } else {
        "</span></pre></details>"
    })
}

impl Entry<'_> {
    fn status(&self) -> &'static str {
        if self.from.is_some() {
            "Renamed"
        } else {
            self.change.status
        }
    }

    fn paths(&self, page: &mut Page<'_, impl Reservations>, anchor: bool) -> Render {
        if let Some((n, source)) = self.from {
            if anchor {
                page.markup(format_args!("<bdi id=\"f{n}\">"))?;
            } else {
                page.text("<bdi>")?;
            }
            page.review_text(source.path, false)?;
            page.text("</bdi> → ")?;
        }
        page.text("<bdi>")?;
        page.review_text(self.change.path, false)?;
        page.text("</bdi></a> ")?;
        stat::badge(page, self.status(), self.stat)
    }

    /// One row of the diff stat, linking the file's section.
    fn row(&self, page: &mut Page<'_, impl Reservations>) -> Render {
        page.markup(format_args!("<li><a href=\"#f{}\">", self.file))?;
        self.paths(page, false)?;
        page.text("</li>")
    }

    /// A section's heading: its paths and stat linking the section, and
    /// a link to the file's own page, where line comments are made; then
    /// the file types, where they say more than the stat.
    fn header(&self, page: &mut Page<'_, impl Reservations>, key: Id, step: usize) -> Render {
        let file = self.file;
        page.markup(format_args!(
            "<section class=\"file\" id=\"f{file}\"><h3><a href=\"#f{file}\">"
        ))?;
        self.paths(page, true)?;
        page.markup(format_args!(
            " <a class=\"view\" href=\"?pr={key}&amp;step={step}&amp;file={file}\">View file</a></h3>"
        ))?;
        if self.change.typed() {
            page.text("<p>")?;
            self.change.describe(page, self.status())?;
            page.text("</p>")?;
        }
        Ok(())
    }

    /// The file's section of a full diff, its changes in context. What
    /// counting already found binary or too large is not read again.
    fn section<A: Reservations>(
        &self,
        page: &mut Page<'_, A>,
        format: Format,
        source: &mut impl Source,
        budget: &mut stat::PageBudget,
        key: Id,
        step: usize,
    ) -> Result<(), Failure> {
        self.header(page, key, step)?;
        let counted = match self.stat {
            stat::Stat::Binary => Some("<p>Binary content. Inspect the blobs with the CLI.</p>"),
            stat::Stat::Large => Some(LARGE),
            stat::Stat::Replaced => Some(REPLACED),
            _ => None,
        };
        match (self.from, counted) {
            (Some(_), _) => page.text("<p>No content change.</p>")?,
            (None, Some(note)) => {
                self.change.submodule(page)?;
                page.text(note)?
            }
            (None, None) => self.change.hunks(page, format, source, budget, self.file)?,
        }
        Ok(page.text("</section>")?)
    }
}

/// What a section says of a change past the preview or reader limits.
pub(super) const LARGE: &str = "<p>Too large to compare here. Use the CLI.</p>";
/// What a section says of a middle past the comparison's bounds.
pub(super) const REPLACED: &str =
    "<p>Large change. Its file page shows the changed region as one replacement.</p>";

/// Git's --stat for one diff: a row per file linking its section, then
/// the totals, which count every file. Rows stop at the page's share.
/// Returns how many rows it listed.
fn diffstat(page: &mut Page<'_, impl Reservations>, listing: &Listing<'_>) -> Result<usize, Error> {
    let mut totals = stat::Totals::default();
    let (mut listed, mut omitted) = (0usize, 0usize);
    for entry in listing.entries() {
        totals.add(entry.stat);
        if omitted > 0 || page.body.len() >= SECTIONS_PAGE {
            omitted += 1;
            continue;
        }
        if listed == 0 {
            page.text("<ul class=\"files\">")?;
        }
        entry.row(page)?;
        listed += 1;
    }
    if listed > 0 {
        page.text("</ul>")?;
    }
    if omitted > 0 {
        let s = if omitted == 1 { "" } else { "s" };
        page.markup(format_args!(
            "<p>{omitted} more file{s} not listed. Use the CLI.</p>"
        ))?;
    }
    if totals.files == 0 {
        page.text("<p>No file changes.</p>")?;
    } else {
        totals.show(page)?;
    }
    Ok(listed)
}

// Rendered changes leave for the client in pieces of about this size.
const CHUNK: usize = 64 << 10;
// What one omitted file's anchors and the closing notice may take.
const ANCHOR: usize = 80;
const NOTICE: usize = 512;

/// Every file's changes in raw order, sent as they are rendered, then
/// `ending`. The whole page stays within MAX_PAGE: once the next file
/// would pass it, one notice keeps the anchors of the files left out
/// and links the first one's own page.
#[allow(clippy::too_many_arguments)]
fn full<A: Reservations, W: Write>(
    page: &mut Page<'_, A>,
    listing: &Listing<'_>,
    format: Format,
    source: &mut impl Source,
    key: Id,
    step: usize,
    listed: usize,
    ending: &[u8],
    stream: &mut Stream<W>,
) -> Result<(), Failure> {
    let count = listing.entries().count();
    // Room for what follows the files from position k on.
    let reserve = |k: usize| {
        listed
            .saturating_sub(k)
            .saturating_mul(ANCHOR)
            .saturating_add(NOTICE + ending.len())
    };
    if page.body.len().saturating_add(reserve(0)) > MAX_PAGE {
        return Err(Error::Limit.into());
    }
    stream.start(page)?;
    let mut budget = stat::PageBudget::for_changes();
    let mut cut = None;
    for (k, entry) in listing.entries().enumerate() {
        let mut mark = page.body.len();
        let before = budget;
        let mut shown = entry.section(page, format, source, &mut budget, key, step);
        if matches!(shown, Err(Failure::Pack(Error::Limit))) && mark > 0 {
            // The unsent part of the page counts against the buffer:
            // send it and give the section the whole buffer, charging
            // its comparison once.
            page.body.truncate(mark);
            stream.flush(page)?;
            mark = 0;
            budget = before;
            shown = entry.section(page, format, source, &mut budget, key, step);
        }
        match shown {
            Ok(()) => {}
            // One file's section alone overflows the page buffer.
            Err(Failure::Pack(Error::Limit)) => {
                page.body.truncate(mark);
                let note = entry.header(page, key, step).and_then(|()| {
                    page.text("<p>Too large to show in a page. Use the CLI.</p></section>")
                });
                if let Err(err) = note {
                    page.body.truncate(mark);
                    return Err(err.into());
                }
            }
            Err(other) => {
                page.body.truncate(mark);
                return Err(other);
            }
        }
        if stream.sent() + page.body.len() + reserve(k + 1) > MAX_PAGE {
            page.body.truncate(mark);
            cut = Some((k, entry.file));
            break;
        }
        if page.body.len() >= CHUNK {
            stream.flush(page)?;
        }
    }
    if let Some((k, file)) = cut {
        for entry in listing.entries().skip(k).take(listed.saturating_sub(k)) {
            page.markup(format_args!("<i id=\"f{}\"></i>", entry.file))?;
            // A rename's deleted half has a file page that links back.
            if let Some((from, _)) = entry.from {
                page.markup(format_args!("<i id=\"f{from}\"></i>"))?;
            }
        }
        let left = count.saturating_sub(k);
        let s = if left == 1 { "" } else { "s" };
        page.markup(format_args!(
            "<p class=\"cut\">The changes of {left} more file{s} are not shown: a page holds at most 2 MiB. <a href=\"?pr={key}&amp;step={step}&amp;file={file}\">Open the first on its own page</a>, which links the next.</p>"
        ))?;
    }
    Ok(page.add(ending)?)
}

fn summary(
    page: &mut Page<'_, impl Reservations>,
    combined: &Listing<'_>,
    series: &[td_git::pack::Revision],
    key: Id,
) -> Result<(), Failure> {
    let (mut added, mut modified, mut deleted, mut types) = (0usize, 0usize, 0usize, 0usize);
    let (mut renamed, mut links, mut modules, mut executable) = (0usize, 0usize, 0usize, 0usize);
    let mut totals = stat::Totals::default();
    for entry in combined.entries() {
        match entry.status() {
            "Added" => added += 1,
            "Modified" => modified += 1,
            "Deleted" => deleted += 1,
            "Type changed" => types += 1,
            "Renamed" => renamed += 1,
            _ => return Err(invalid().into()),
        }
        totals.add(entry.stat);
        let old = entry
            .from
            .map_or(entry.change.old.mode, |(_, c)| c.old.mode);
        let modes = [old, entry.change.new.mode];
        links += usize::from(modes.contains(&"120000"));
        modules += usize::from(modes.contains(&"160000"));
        executable += usize::from(old != "100755" && entry.change.new.mode == "100755");
    }
    let files = totals.files;
    let commits = series.len();
    let plural = |n| if n == 1 { "" } else { "s" };
    page.markup(format_args!(
        r#"<section class="overview" aria-label="Change summary"><strong>{commits} commit{} · {files} file{} against main</strong>
        <br>{added} added · {modified} modified · {deleted} deleted · {renamed} renamed · {types} type change{}"#,
        plural(commits), plural(files), plural(types)
    ))?;
    if links + modules + executable > 0 {
        page.markup(format_args!(
            r#"<p>{links} symlink{} · {modules} submodule{} · {executable} newly executable</p>"#,
            plural(links),
            plural(modules)
        ))?;
    }
    page.text("<ol id=\"commits\">")?;
    let mut room = MESSAGES_ESCAPED;
    for (i, revision) in series.iter().take(SERIES_LINKS).enumerate() {
        page.markup(format_args!(
            r#"<li><a href="?pr={key}&amp;commit={}"><bdi>"#,
            i + 1
        ))?;
        let message = message(&revision.body).ok();
        let (subject, body) = message.map_or((None, ""), |m| {
            m.split_once('\n')
                .map_or((Some(m), ""), |(s, b)| (Some(s), b))
        });
        let cut = excerpt(page, self::subject(subject))?;
        page.text("</bdi></a>")?;
        match message {
            // What the row cuts off the subject is not lost from the page.
            Some(m) => rest(page, if cut { m } else { body }, commits == 1, &mut room)?,
            None => page.text("<p>The message is not plain text: see the commit's page.</p>")?,
        }
        page.text("</li>")?;
    }
    page.text("</ol>")?;
    if commits > SERIES_LINKS {
        page.markup(format_args!(
            r#"<a href="?pr={key}&amp;commit={}">{} more in series</a>"#,
            SERIES_LINKS + 1,
            commits - SERIES_LINKS
        ))?;
    }
    page.text(
        r##"</section><nav class="groups" aria-label="Review sections">
        <a href="#files">Files</a><a href="#changes">Changes</a>
        <a href="#checks">Checks</a><a href="#decision">Decision</a></nav>"##,
    )?;
    Ok(())
}

fn file_links(
    page: &mut Page<'_, impl Reservations>,
    key: Id,
    choice: FileChoice,
    next: bool,
) -> Render {
    let FileChoice { step, file } = choice;
    page.text(r#"<nav class="groups" aria-label="File navigation">"#)?;
    if file > 1 {
        page.markup(format_args!(
            r#"<a href="?pr={key}&amp;step={step}&amp;file={}">Previous file</a>"#,
            file - 1
        ))?;
    }
    if step == 0 {
        page.markup(format_args!(
            r#"<a href="?pr={key}#f{file}">Back to PR</a>"#
        ))?;
    } else {
        page.markup(format_args!(
            r#"<a href="?pr={key}&amp;commit={step}#f{file}">Back to commit {step}</a>"#
        ))?;
    }
    if next {
        page.markup(format_args!(
            r#"<a href="?pr={key}&amp;step={step}&amp;file={}">Next file</a>"#,
            file + 1
        ))?;
    } else {
        page.markup(format_args!(r#"<a href="?pr={key}#decision">Decision</a>"#))?;
    }
    page.text("</nav>")
}

fn commit_links(
    page: &mut Page<'_, impl Reservations>,
    key: Id,
    step: usize,
    count: usize,
) -> Render {
    page.text(r#"<nav class="groups" aria-label="Commit navigation">"#)?;
    if step > 1 {
        page.markup(format_args!(
            r#"<a href="?pr={key}&amp;commit={}">Previous commit</a>"#,
            step - 1
        ))?;
    }
    page.markup(format_args!(r#"<a href="?pr={key}">Back to PR</a>"#))?;
    if step < count {
        page.markup(format_args!(
            r#"<a href="?pr={key}&amp;commit={}">Next commit</a>"#,
            step + 1
        ))?;
    } else {
        page.markup(format_args!(r#"<a href="?pr={key}#decision">Decision</a>"#))?;
    }
    page.text("</nav>")
}

pub(super) fn anchor<'a>(
    admission: &impl Reservations,
    ticket: &Ticket,
    selected: Selected,
    choice: FileChoice,
    side: &str,
    line: u64,
    path: &'a mut [u8; feedback::PATH_LIMIT],
) -> Result<(&'a [u8], Id), Failure> {
    let pair = ticket.pair(selected)?;
    let who = Committer::parse(&ticket.who).ok_or_else(invalid)?;
    let (len, blob) = pair.inspect(admission, |topic, onto| {
        let mut series = Vec::new();
        let mut raw = Vec::new();
        topic
            .landing_review(
                onto,
                ticket.through,
                who,
                Some(choice.step),
                &mut series,
                &mut raw,
            )
            .map_err(|e| match e {
                td_git::pack::ReplayError::NoSelection => Failure::Usage,
                other => other.into(),
            })?;
        if series.last().ok_or_else(invalid)?.id != ticket.result {
            return Err(Failure::CandidateMismatch);
        }
        let mut input = raw.as_slice();
        if choice.step != 0 {
            original(ticket.format, &mut input)?;
        }
        let (change, partner, _) = select(admission, ticket.format, &mut input, choice)?;
        if partner.is_some() || change.old.id == change.new.id || change.path.len() > path.len() {
            return Err(Failure::Usage);
        }
        let old = change.old.read(ticket.format, onto, topic)?;
        let new = change.new.read(ticket.format, topic, onto)?;
        let (before, after) = lines::preview(&old, &new).map_err(|_| Failure::Usage)?;
        let (value, oid) = match side {
            "old" => (before, change.old.id),
            "new" => (after, change.new.id),
            _ => return Err(Failure::Usage),
        };
        if line == 0 || line > value.split_inclusive('\n').count() as u64 {
            return Err(Failure::Usage);
        }
        let blob = Id::from_hex(ticket.format, oid).ok_or_else(invalid)?;
        path.get_mut(..change.path.len())
            .ok_or(Failure::Usage)?
            .copy_from_slice(change.path);
        Ok((change.path.len(), blob))
    })?;
    Ok((path.get(..len).ok_or_else(invalid)?, blob))
}

/// One file's page: the selected change with line numbers, where line
/// comments are drafted.
pub(super) fn file<A: Reservations>(
    page: &mut Page<'_, A>,
    ticket: &Ticket,
    selected: Selected,
    key: Id,
    choice: FileChoice,
    drafts: Option<u64>,
) -> Result<(), Failure> {
    let pair = ticket.pair(selected)?;
    let who = Committer::parse(&ticket.who).ok_or_else(invalid)?;
    let admission = page.admission;
    pair.inspect(admission, |topic, onto| {
        let (mut series, mut raw) = (Vec::new(), Vec::new());
        topic
            .landing_review(
                onto,
                ticket.through,
                who,
                Some(choice.step),
                &mut series,
                &mut raw,
            )
            .map_err(|e| match e {
                td_git::pack::ReplayError::NoSelection => Failure::Usage,
                other => other.into(),
            })?;
        if series.last().ok_or_else(invalid)?.id != ticket.result {
            return Err(Failure::CandidateMismatch);
        }
        let mut input = raw.as_slice();
        let commit = if let Some(i) = choice.step.checked_sub(1) {
            let source = original(ticket.format, &mut input)?;
            Some((source, series.get(i).ok_or(Failure::Usage)?))
        } else {
            None
        };
        let (change, partner, next) = select(admission, ticket.format, &mut input, choice)?;
        file_links(page, key, choice, next)?;
        if let Some((source, commit)) = commit {
            heading(page, choice.step, source, commit, true)?;
        } else {
            page.text("<h2>Combined diff against main</h2>")?;
        }
        let commentable = match partner {
            Some(other) => {
                renamed(page, change, other)?;
                false
            }
            None => change.preview(page, ticket.format, topic, onto)?,
        };
        if commentable {
            if let Some(count) = drafts {
                feedback::form(page, key, choice, count)?;
            }
        }
        file_links(page, key, choice, next)?;
        Ok(())
    })
}

/// The PR page from its change summary on: the commit list, the diff
/// stat and every file's changes against main, sent as they are
/// rendered, then the replay's source base and `tail`.
pub(super) fn pr<A: Reservations, W: Write>(
    page: &mut Page<'_, A>,
    ticket: &Ticket,
    selected: Selected,
    key: Id,
    stream: &mut Stream<W>,
    tail: impl FnOnce(&mut Page<'_, A>, &mut Reader<'_, A>, bool) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let pair = ticket.pair(selected)?;
    let who = Committer::parse(&ticket.who).ok_or_else(invalid)?;
    let admission = page.admission;
    pair.inspect(admission, |topic, onto| {
        let (mut series, mut raw) = (Vec::new(), Vec::new());
        let base =
            topic.landing_review(onto, ticket.through, who, Some(0), &mut series, &mut raw)?;
        let last = series.last().ok_or_else(invalid)?;
        if last.id != ticket.result {
            return Err(Failure::CandidateMismatch);
        }
        let tree = Commit::parse(ticket.format, &last.body)
            .ok_or_else(invalid)?
            .tree;
        let mut input = raw.as_slice();
        let mut listing = Listing::read(admission, ticket.format, &mut input)?;
        if !input.is_empty() {
            return Err(invalid().into());
        }
        let mut counter = Counter::new(
            ticket.format,
            Closures { topic, onto },
            stat::PageBudget::starting_now(),
        );
        listing.measure(admission, &mut counter)?;
        summary(page, &listing, &series, key)?;
        page.text("<h2 id=\"files\">Files</h2>")?;
        let listed = diffstat(page, &listing)?;
        page.text("<h2 id=\"changes\">Changes</h2>")?;
        let mut ending = Page {
            admission,
            body: Vec::new(),
        };
        ending.markup(format_args!(
            "<details><summary>Source base and result tree</summary><dl><dt>Source base</dt><dd><code>{base}</code></dd><dt>Result tree</dt><dd><code>{tree}</code></dd></dl></details>"
        ))?;
        let merged = counter.source.topic.merged_text();
        tail(&mut ending, counter.source.onto, merged)?;
        full(
            page,
            &listing,
            ticket.format,
            &mut counter.source,
            key,
            0,
            listed,
            &ending.body,
            stream,
        )
    })
}

/// One commit's page: its message, diff stat and every file's changes
/// against its parent in the replay, sent as they are rendered.
pub(super) fn commit<A: Reservations, W: Write>(
    page: &mut Page<'_, A>,
    ticket: &Ticket,
    selected: Selected,
    key: Id,
    step: usize,
    stream: &mut Stream<W>,
) -> Result<(), Failure> {
    let pair = ticket.pair(selected)?;
    let who = Committer::parse(&ticket.who).ok_or_else(invalid)?;
    let admission = page.admission;
    pair.inspect(admission, |topic, onto| {
        let (mut series, mut raw) = (Vec::new(), Vec::new());
        topic
            .landing_review(onto, ticket.through, who, Some(step), &mut series, &mut raw)
            .map_err(|e| match e {
                td_git::pack::ReplayError::NoSelection => Failure::Usage,
                other => other.into(),
            })?;
        if series.last().ok_or_else(invalid)?.id != ticket.result {
            return Err(Failure::CandidateMismatch);
        }
        let mut input = raw.as_slice();
        let source = original(ticket.format, &mut input)?;
        let commit = series
            .get(step.checked_sub(1).ok_or(Failure::Usage)?)
            .ok_or(Failure::Usage)?;
        let mut listing = Listing::read(admission, ticket.format, &mut input)?;
        if !input.is_empty() {
            return Err(invalid().into());
        }
        let mut counter = Counter::new(
            ticket.format,
            Closures { topic, onto },
            stat::PageBudget::starting_now(),
        );
        listing.measure(admission, &mut counter)?;
        commit_links(page, key, step, series.len())?;
        heading(page, step, source, commit, false)?;
        page.text("<h2 id=\"files\">Files</h2>")?;
        let listed = diffstat(page, &listing)?;
        page.text("<h2 id=\"changes\">Changes</h2>")?;
        let mut ending = Page {
            admission,
            body: Vec::new(),
        };
        commit_links(&mut ending, key, step, series.len())?;
        full(
            page,
            &listing,
            ticket.format,
            &mut counter.source,
            key,
            step,
            listed,
            &ending.body,
            stream,
        )
    })
}

fn original(format: Format, input: &mut &[u8]) -> Result<Id, Failure> {
    let source = std::str::from_utf8(field(input)?).map_err(|_| invalid())?;
    Ok(Id::from_hex(format, source).ok_or_else(invalid)?)
}

/// A commit's message, shown on its own page and folded on a file
/// page, then its IDs and headers in details.
fn heading(
    page: &mut Page<'_, impl Reservations>,
    step: usize,
    source: Id,
    commit: &td_git::pack::Revision,
    folded: bool,
) -> Render {
    let (headers, message) = commit_parts(&commit.body)?;
    page.markup(format_args!("<h2 id=\"commit{step}\">Commit {step}</h2>"))?;
    if folded {
        page.text("<details><summary>Commit message</summary>")?;
    }
    // HTML drops a leading line feed immediately following <pre>.
    page.text("<pre class=\"commit\"><span>")?;
    page.review_text(message, true)?;
    page.text("</span></pre>")?;
    if folded {
        page.text("</details>")?;
    }
    page.text("<details><summary>Commit details</summary><dl>")?;
    page.markup(format_args!(
        "<dt>Submitted</dt><dd><code>{source}</code></dd>"
    ))?;
    page.markup(format_args!(
        "<dt>Proposed</dt><dd><code>{}</code></dd></dl>",
        commit.id
    ))?;
    page.text("<pre class=\"commit\">")?;
    page.review_text(headers, true)?;
    page.text("</pre></details>")
}

pub(super) const MAX_INPUT: usize = 256 << 10;

// A visible CR takes 15 bytes. Other expansions need at most 15
// bytes per two input bytes, leaving at least 128 KiB for markup.
pub(super) fn fits_review(bytes: &[u8], limit: usize) -> bool {
    bytes.len() <= limit && bytes.iter().filter(|&&b| b == b'\r').count() <= limit - bytes.len()
}

fn commit_parts(body: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let split = body
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .ok_or(Error::Limit)?;
    Ok((
        body.get(..split).ok_or(Error::Limit)?,
        body.get(split + 2..).ok_or(Error::Limit)?,
    ))
}

fn message(body: &[u8]) -> Result<&str, Error> {
    let (_, message) = commit_parts(body)?;
    std::str::from_utf8(message)
        .ok()
        .filter(|m| !m.contains('\0'))
        .ok_or(Error::Limit)
}

// Same replay and path selection as the combined browser view. Never
// include identities, untouched files, intermediate trees or a checkout.
pub(super) fn briefing(
    admission: &impl Reservations,
    ticket: &Ticket,
    selected: Selected,
) -> Result<Vec<u8>, Failure> {
    let pair = ticket.pair(selected)?;
    let who = Committer::parse(&ticket.who).ok_or_else(invalid)?;
    pair.inspect(admission, |topic, onto| {
        let (mut series, mut raw) = (Vec::new(), Vec::new());
        topic.landing_review(onto, ticket.through, who, Some(0), &mut series, &mut raw)?;
        if series.last().ok_or_else(invalid)?.id != ticket.result {
            return Err(Failure::CandidateMismatch);
        }
        let mut data =
            td_alloc::filled_vec(admission, MAX_INPUT, 0u8).map_err(|_| refs::Error::Allocation)?;
        let mut out = data.as_mut_slice();
        writeln!(
            out,
            "commit {}\n\nCombined landing on {}\n",
            ticket.result, ticket.against
        )
        .map_err(|_| Error::Limit)?;
        for commit in &series {
            let message = message(&commit.body)?;
            writeln!(out, "Message for {}\n{message}\n", commit.id).map_err(|_| Error::Limit)?;
        }
        writeln!(
            out,
            "Combined diff (-old line / +new line, unchanged lines omitted)"
        )
        .map_err(|_| Error::Limit)?;
        let mut input = raw.as_slice();
        let mut files = 0;
        while !input.is_empty() {
            files += 1;
            if files > 64 {
                return Err(Error::Limit.into());
            }
            let change = Change::parse(field(&mut input)?, field(&mut input)?)?;
            let path = std::str::from_utf8(change.path).map_err(|_| Error::Limit)?;
            writeln!(
                out,
                "\n{} {path:?}\n{} {} -> {} {}",
                change.status, change.old.mode, change.old.id, change.new.mode, change.new.id
            )
            .map_err(|_| Error::Limit)?;
            if change.old.id != change.new.id {
                let old = change.old.read(ticket.format, onto, topic)?;
                let new = change.new.read(ticket.format, topic, onto)?;
                lines::changed(admission, &mut out, &old, &new)?;
            }
        }
        let n = MAX_INPUT - out.len();
        data.truncate(n);
        if !fits_review(&data, MAX_INPUT) {
            return Err(Error::Limit.into());
        }
        Ok(data)
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;
    use td_git::pack::Revision;

    #[test]
    fn validate_only_disclosed_message_bytes() {
        assert_eq!(message(b"author \xff\n\nok\n\nbody"), Ok("ok\n\nbody"));
        assert_eq!(message(b"header\n\nbad\xff"), Err(Error::Limit));
        assert_eq!(message(b"header\n\nbad\0"), Err(Error::Limit));
    }

    fn rendered(run: impl FnOnce(&mut Page<'_, Alloc>) -> Result<(), Failure>) -> String {
        let admission = Alloc::UNLIMITED;
        let mut page = Page {
            admission: &admission,
            body: Vec::new(),
        };
        run(&mut page).ok().unwrap();
        String::from_utf8(page.body).unwrap()
    }

    #[test]
    fn subject_excerpts_bound_raw_and_escaped_bytes() {
        let show = |s: &str| rendered(|page| Ok(excerpt(page, s).map(drop)?));
        assert_eq!(show(&"a".repeat(96)), "a".repeat(96));
        for blank in [None, Some(""), Some(" \t")] {
            assert_eq!(show(subject(blank)), "(no text subject)");
        }
        assert_eq!(show(subject(Some("a"))), "a");
        let wide = format!("{}界end", "a".repeat(95));
        assert_eq!(show(&wide), format!("{}…", "a".repeat(95)));
        let marked = show(&format!("x{}", "\r".repeat(95)));
        assert!(marked.starts_with("x<em>U+000D</em>") && marked.ends_with("</em>…"));
        assert_eq!(marked.matches("<em>").count(), 17);
        assert_eq!(marked.matches("</em>").count(), 17);
        assert!(marked.len() <= SUBJECT_ESCAPED + "…".len());
    }

    #[test]
    fn two_hundred_worst_case_subjects_fit_the_list_budget() {
        let worst = [
            format!("x{}", "\r".repeat(95)),
            "\u{061c}".repeat(48),
            "\u{202e}".repeat(32),
            "\"".repeat(96),
        ];
        let series: Vec<Revision> = (0..201)
            .map(|i| Revision {
                id: Id::Sha1([0; 20]),
                body: format!("tree 0\n\n{}\n\nbody", worst.get(i % 4).unwrap()).into_bytes(),
            })
            .collect();
        let html = rendered(|page| {
            let mut raw: &[u8] = b"";
            let combined = Listing::read(page.admission, Format::Sha1, &mut raw)?;
            summary(page, &combined, &series, Id::Sha256([0; 32]))
        });
        let (_, list) = html.split_once("<ol id=\"commits\">").unwrap();
        let (list, rest) = list.split_once("</ol>").unwrap();
        assert_eq!(list.matches("<li>").count(), 200);
        assert_eq!(list.matches("…</bdi>").count(), 200);
        // Every subject here is cut, so a row holds the whole message, or
        // says where it is once the room is gone.
        let rows = |s: &str| list.matches(s).count();
        assert!(rows("\n\nbody</span></pre>") > 100);
        assert_eq!(
            rows("<details>") + rows("The full message is on the commit's page."),
            200
        );
        assert!(!list.contains("<details open>"));
        assert!(
            list.len() <= MESSAGES_ESCAPED + (112 << 10),
            "{}",
            list.len()
        );
        let more = format!(
            "<a href=\"?pr={}&amp;commit=201\">1 more in series</a>",
            "0".repeat(64)
        );
        assert!(rest.starts_with(&more), "{rest}");
    }

    #[test]
    fn the_pr_page_holds_each_message_within_its_bounds() {
        let show = |messages: &[String]| {
            let series: Vec<Revision> = messages
                .iter()
                .map(|m| Revision {
                    id: Id::Sha1([0; 20]),
                    body: format!("tree 0\n\n{m}").into_bytes(),
                })
                .collect();
            rendered(|page| {
                let mut raw: &[u8] = b"";
                let combined = Listing::read(page.admission, Format::Sha1, &mut raw)?;
                summary(page, &combined, &series, Id::Sha256([0; 32]))
            })
        };
        let one = show(&["Subject\n\nWhy <b>\n\nMore\n".into()]);
        assert!(one.contains("<details open>"), "{one}");
        assert!(
            one.contains("<span>Why &lt;b&gt;\n\nMore</span></pre></details></li>"),
            "{one}"
        );
        assert!(!show(&["Subject\n".into()]).contains("<details"));
        let long = format!("{} end", "a".repeat(SUBJECT_BYTES));
        assert!(show(&[long.clone()]).contains(&format!("<span>{long}</span>")));
        let cut = show(&[format!("S\n\n{}", "a".repeat(MESSAGE_BYTES + 1))]);
        assert!(cut.contains("a…</span></pre><p>The rest is on the commit's page."));
        let straddle = show(&[format!("S\n\n{}界", "a".repeat(MESSAGE_BYTES - 1))]);
        assert!(straddle.contains("a…</span>") && !straddle.contains('界'));
        // A subject the escaped bound cuts is whole below its row too.
        let quoted = "\"".repeat(60);
        let quoted = show(&[format!("{quoted}\n\nbody")]);
        assert!(quoted.contains("…</bdi></a><details open>"), "{quoted}");
        assert!(quoted.contains(&format!("<span>{}\n\nbody</span>", "&quot;".repeat(60))));
        assert!(!show(&["S\n\n \t\n".into()]).contains("<details"));
        let marks = show(&["S\n\na\rb\u{202e}c".into()]);
        assert!(marks.contains("<span>a<em>U+000D</em>b<em>U+202E</em>c</span>"));
        assert!(show(&["S\n\nbody\0".into()]).contains("not plain text"));
        // One message past the room for all is cut, and ends the room.
        let wide = format!("S\n\nx{}", "\r".repeat(12 << 10));
        let mut many = vec![wide, "S\n\nsmall".into()];
        let two = show(&many);
        assert!(two.contains("</em>…</span></pre><p>The rest is on the commit's page."));
        assert!(!two.contains("small"));
        many.resize(200, "S\n\nsmall".into());
        let full = show(&many);
        assert_eq!(full.matches("<details>").count(), 1);
        let left = "The full message is on the commit's page.";
        assert_eq!(full.matches(left).count(), 199);
        assert_eq!(full.matches("</li>").count(), 200);
        assert!(full.len() < MESSAGES_ESCAPED + (64 << 10), "{}", full.len());
    }

    const EMPTY: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
    const ZERO: &str = "0000000000000000000000000000000000000000";

    fn record(raw: &mut Vec<u8>, status: char, mode: &str, id: &str, path: &str) {
        let (old, new) = match status {
            'A' => (("000000", ZERO), (mode, id)),
            'D' => ((mode, id), ("000000", ZERO)),
            _ => ((mode, ZERO), (mode, id)),
        };
        raw.extend_from_slice(
            format!(
                ":{} {} {} {} {status}\0{path}\0",
                old.0, new.0, old.1, new.1
            )
            .as_bytes(),
        );
    }

    fn blob(n: u8) -> String {
        format!("{n:02x}").repeat(20)
    }

    fn pairs(raw: &[u8]) -> Vec<(usize, Option<usize>)> {
        let admission = Alloc::UNLIMITED;
        let mut input = raw;
        let listing = Listing::read(&admission, Format::Sha1, &mut input)
            .ok()
            .unwrap();
        assert!(input.is_empty());
        listing
            .entries()
            .map(|e| (e.file, e.from.map(|(n, _)| n)))
            .collect()
    }

    #[test]
    fn exact_renames_pair_by_blob_and_mode() {
        let mut raw = Vec::new();
        record(&mut raw, 'D', "100644", &blob(1), "a");
        record(&mut raw, 'D', "100755", &blob(2), "b");
        record(&mut raw, 'D', "100644", EMPTY, "c");
        record(&mut raw, 'D', "100644", &blob(3), "d");
        record(&mut raw, 'D', "100644", &blob(3), "e");
        record(&mut raw, 'D', "160000", &blob(4), "f");
        record(&mut raw, 'M', "100644", &blob(5), "g");
        record(&mut raw, 'A', "100644", &blob(2), "h");
        record(&mut raw, 'A', "100644", &blob(3), "i");
        record(&mut raw, 'A', "100644", EMPTY, "j");
        record(&mut raw, 'A', "160000", &blob(4), "k");
        record(&mut raw, 'A', "100644", &blob(1), "l");
        assert_eq!(
            pairs(&raw),
            [
                (2, None),
                (3, None),
                (5, None),
                (6, None),
                (7, None),
                (8, None),
                (9, Some(4)),
                (10, None),
                (11, None),
                (12, Some(1)),
            ]
        );
    }

    #[test]
    fn rename_pairing_is_bounded() {
        let mut raw = Vec::new();
        record(&mut raw, 'D', "100644", &blob(1), "a");
        record(&mut raw, 'A', "100644", &blob(1), "b");
        assert_eq!(pairs(&raw), [(2, Some(1))]);
        for n in 2..RENAME_LIMIT {
            record(&mut raw, 'M', "100644", &blob(2), &format!("m{n}"));
        }
        assert_eq!(pairs(&raw).first(), Some(&(2, Some(1))));
        record(&mut raw, 'M', "100644", &blob(2), "z");
        assert_eq!(pairs(&raw).len(), RENAME_LIMIT + 1);
        assert_eq!(pairs(&raw).first(), Some(&(1, None)));
    }

    fn line(raw: &mut Vec<u8>, modes: (&str, &str), ids: (&str, &str), status: char, path: &str) {
        let line = format!(
            ":{} {} {} {} {status}\0{path}\0",
            modes.0, modes.1, ids.0, ids.1
        );
        raw.extend_from_slice(line.as_bytes());
    }

    /// Blob n holds n distinct lines; one blob may hit the reader limit.
    struct Fake {
        reads: usize,
        limit: Option<Id>,
    }

    impl Source for Fake {
        fn blob(&mut self, id: Id, _new: bool) -> Result<Vec<u8>, Failure> {
            self.reads += 1;
            if Some(id) == self.limit {
                return Err(Failure::Pack(Error::Limit));
            }
            let n = id.as_bytes().first().copied().unwrap_or(0);
            Ok((0..n)
                .flat_map(|i| format!("{n}-{i}\n").into_bytes())
                .collect())
        }
    }

    fn later() -> stat::PageBudget {
        stat::PageBudget::new(std::time::Instant::now() + std::time::Duration::from_secs(600))
    }

    const ENDING: &str = "<p>end</p>";

    /// A page's diff stat and full diff as `pr` and `commit` render
    /// them past `filled` bytes, `padding` more after the diff stat,
    /// with the reads counting took and the
    /// reads in all, or None once the page cannot hold them.
    fn diff_page(
        raw: &[u8],
        limit: Option<u8>,
        step: usize,
        (filled, padding): (usize, usize),
    ) -> Option<(String, usize, usize)> {
        let admission = Alloc::UNLIMITED;
        let limit = limit.map(|n| Id::Sha1([n; 20]));
        let mut counter = Counter::new(Format::Sha1, Fake { reads: 0, limit }, later());
        let mut input = raw;
        let mut listing = Listing::read(&admission, Format::Sha1, &mut input)
            .ok()
            .unwrap();
        assert!(input.is_empty());
        listing.measure(&admission, &mut counter).ok().unwrap();
        let counted = counter.source.reads;
        let mut page = Page {
            admission: &admission,
            body: vec![b' '; filled],
        };
        let listed = diffstat(&mut page, &listing).unwrap();
        page.body.resize(page.body.len() + padding, b' ');
        let mut out = Vec::new();
        let mut stream = Stream::new(&mut out);
        let key = Id::Sha256([0; 32]);
        let source = &mut counter.source;
        let result = full(
            &mut page,
            &listing,
            Format::Sha1,
            source,
            key,
            step,
            listed,
            ENDING.as_bytes(),
            &mut stream,
        );
        if matches!(result, Err(Failure::Pack(Error::Limit))) && stream.state == Sending::Buffered {
            return None;
        }
        result.ok().unwrap();
        stream.end(&page.body, Ok("")).ok().unwrap();
        let text = String::from_utf8(out).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("Status: 200 OK\r\n") && !head.contains("Content-Length"));
        assert!(body.len() <= MAX_PAGE, "{}", body.len());
        Some((body.trim_start().to_owned(), counted, counter.source.reads))
    }

    fn page_of(raw: &[u8], limit: Option<u8>, step: usize) -> (String, usize, usize) {
        diff_page(raw, limit, step, (0, 0)).unwrap()
    }

    fn file_page(step: usize, file: usize) -> String {
        format!(
            " <a class=\"view\" href=\"?pr={}&amp;step={step}&amp;file={file}\">View file</a></h3>",
            "0".repeat(64)
        )
    }

    fn stat_of(path: &str, stat: &str) -> String {
        format!(r#"<bdi>{path}</bdi></a> <span class="stat">{stat}</span>"#)
    }

    fn lines_of(added: u32, removed: u32) -> String {
        format!(r#"<b class="add">+{added}</b> <b class="del">−{removed}</b>"#)
    }

    #[test]
    fn file_sections_escape_untrusted_paths_without_script() {
        let mut raw = Vec::new();
        record(&mut raw, 'D', "120000", &blob(1), "<old>&\"");
        record(&mut raw, 'A', "120000", &blob(1), "new\u{202e}<script>");
        let (html, counted, reads) = page_of(&raw, None, 3);
        assert_eq!((counted, reads), (0, 0));
        assert!(!html.contains("<script") && !html.contains("<old>"));
        let paths = "&lt;old&gt;&amp;&quot;</bdi> → <bdi>new<em>U+202E</em>&lt;script&gt;</bdi></a> <span class=\"stat\">renamed ";
        assert!(html.starts_with(&format!(
            "<ul class=\"files\"><li><a href=\"#f2\"><bdi>{paths}"
        )));
        let section =
            format!("<section class=\"file\" id=\"f2\"><h3><a href=\"#f2\"><bdi id=\"f1\">{paths}");
        assert!(html.contains(&section), "{html}");
        let tail = format!(
            "{}<p>Renamed · symlink</p><p>No content change.</p></section>{ENDING}",
            file_page(3, 2)
        );
        assert!(html.ends_with(&tail), "{html}");
        // An exact rename counts as unchanged lines.
        assert!(html.contains(&format!("renamed {}</span>", lines_of(0, 0))));
        assert_eq!(html.matches("<section").count(), 1);
    }

    #[test]
    fn counting_reads_only_what_it_must() {
        let mut raw = Vec::new();
        line(
            &mut raw,
            ("100644", "100755"),
            (&blob(1), &blob(1)),
            'M',
            "mode",
        );
        line(
            &mut raw,
            ("000000", "160000"),
            (ZERO, &blob(9)),
            'A',
            "module",
        );
        line(
            &mut raw,
            ("100644", "160000"),
            (&blob(2), &blob(9)),
            'T',
            "swap",
        );
        line(
            &mut raw,
            ("100644", "100644"),
            (&blob(2), &blob(3)),
            'M',
            "text",
        );
        let (html, counted, reads) = page_of(&raw, None, 0);
        assert_eq!((counted, reads), (3, 6));
        let module = format!("<code>{}</code>", blob(9));
        for value in [
            stat_of("mode", &lines_of(0, 0)),
            stat_of("module", "added submodule"),
            stat_of("swap", &format!("type changed {}", lines_of(0, 2))),
            stat_of("text", &lines_of(3, 2)),
            "4 files changed, 3 insertions(+), 4 deletions(−)</p>".to_owned(),
            format!(
                "{}<p>Modified · regular file → executable</p><p>No content change.</p>",
                file_page(0, 1)
            ),
            format!("<p>Submodule <code>none</code> → {module}</p></section>"),
            format!("<p>Submodule <code>none</code> → {module}</p><pre class=\"diff\">"),
            "<del>-2-0\n-2-1\n</del></pre>".to_owned(),
        ] {
            assert!(html.contains(&value), "{value}\n{html}");
        }
    }

    #[test]
    fn sections_show_git_hunks_with_linked_headers() {
        // Old: lines 0..20; new: line 2 changed, line 15 removed, one
        // line appended without a final LF.
        let old: String = (0..20).map(|i| format!("l{i}\n")).collect();
        let mut new: String = (0..20)
            .filter(|i| *i != 15)
            .map(|i| match i {
                2 => "two\n".to_owned(),
                _ => format!("l{i}\n"),
            })
            .collect();
        new.push_str("tail<&>");
        let admission = Alloc::UNLIMITED;
        let mut page = Page {
            admission: &admission,
            body: Vec::new(),
        };
        lines::hunks(&mut page, old.as_bytes(), new.as_bytes(), &mut later(), 7).unwrap();
        let html = String::from_utf8(page.body).unwrap();
        let first = "<a class=\"hunk\" id=\"f7-1\" href=\"#f7-1\">@@ -1,6 +1,6 @@</a>\n l0\n l1\n<del>-l2\n</del><ins>+two\n</ins> l3\n l4\n l5\n";
        let second = "<a class=\"hunk\" id=\"f7-2\" href=\"#f7-2\">@@ -13,8 +13,8 @@</a>\n l12\n l13\n l14\n<del>-l15\n</del> l16\n l17\n l18\n l19\n<ins>+tail&lt;&amp;&gt;<em> · No final LF</em>\n</ins></pre>";
        assert_eq!(html, format!("<pre class=\"diff\">{first}{second}"));
        // A file whose new side is empty names line 0 there, as Git.
        let mut page = Page {
            admission: &admission,
            body: Vec::new(),
        };
        lines::hunks(&mut page, b"a\n", b"", &mut later(), 1).unwrap();
        let html = String::from_utf8(page.body).unwrap();
        assert!(
            html.contains("@@ -1,1 +0,0 @@</a>\n<del>-a\n</del></pre>"),
            "{html}"
        );
    }

    #[test]
    fn reader_limits_close_the_comparison_budget() {
        let mut raw = Vec::new();
        line(
            &mut raw,
            ("100644", "100644"),
            (&blob(4), &blob(5)),
            'M',
            "big",
        );
        line(
            &mut raw,
            ("100644", "100644"),
            (&blob(4), &blob(6)),
            'M',
            "again",
        );
        line(
            &mut raw,
            ("100644", "100644"),
            (&blob(2), &blob(3)),
            'M',
            "text",
        );
        line(
            &mut raw,
            ("100644", "100755"),
            (&blob(1), &blob(1)),
            'M',
            "mode",
        );
        let (html, counted, reads) = page_of(&raw, Some(4), 0);
        assert_eq!((counted, reads), (1, 2));
        assert!(html.contains(&stat_of("big", "large")));
        assert!(html.contains(&stat_of("again", "not counted")));
        assert!(html.contains(&stat_of("text", "not counted")));
        assert!(html.contains(&stat_of("mode", &lines_of(0, 0))));
        assert!(html.contains(
            "4 files changed, 0 insertions(+), 0 deletions(−) · lines not counted for 3 files</p>"
        ));
        let limits = "<p>Over the repository reader's limits. Use the CLI.</p></section>";
        // Counting found the first large: it is not read again. The
        // second reaches the reader limit, which spends the budget.
        assert!(html.contains(&format!("{}{LARGE}</section>", file_page(0, 1))));
        assert!(html.contains(&format!("{}{limits}", file_page(0, 2))));
        assert!(html.contains(&format!("{}{SPENT}</section>", file_page(0, 3))));
        // A submodule's IDs stay shown though its file side is not read
        // again.
        let mut raw = Vec::new();
        line(
            &mut raw,
            ("100644", "160000"),
            (&blob(4), &blob(9)),
            'T',
            "swap",
        );
        let (html, counted, reads) = page_of(&raw, Some(4), 0);
        assert_eq!((counted, reads), (1, 1));
        let module = format!(
            "<p>Submodule <code>none</code> → <code>{}</code></p>",
            blob(9)
        );
        assert!(
            html.contains(&format!("{module}{LARGE}</section>")),
            "{html}"
        );
    }

    #[test]
    fn diff_stats_give_way_to_one_line_past_their_page_share() {
        let mut raw = Vec::new();
        line(
            &mut raw,
            ("100644", "100755"),
            (&blob(1), &blob(1)),
            'M',
            "a",
        );
        line(
            &mut raw,
            ("100644", "100755"),
            (&blob(1), &blob(1)),
            'M',
            "b",
        );
        for (filled, shown, rest) in [
            (SECTIONS_PAGE, 0, "2 more files not listed"),
            (SECTIONS_PAGE - 1, 1, "1 more file not listed"),
        ] {
            let (html, _, _) = diff_page(&raw, None, 0, (filled, 0)).unwrap();
            let (stat, changes) = html.split_once("deletions(−)</p>").unwrap();
            assert_eq!(stat.matches("<li>").count(), shown);
            assert!(stat.contains(&format!("<p>{rest}. Use the CLI.</p>")));
            assert!(stat.ends_with("2 files changed, 0 insertions(+), 0 "));
            // Every file's changes still follow.
            assert_eq!(changes.matches("<section").count(), 2);
        }
    }

    #[test]
    fn full_diffs_stop_at_the_page_limit_with_anchors_and_a_link() {
        let mut raw = Vec::new();
        for path in ["a", "b", "c"] {
            line(
                &mut raw,
                ("100644", "100644"),
                (&blob(200), &blob(201)),
                'M',
                path,
            );
        }
        // An exact rename: one section, the anchors of both halves.
        record(&mut raw, 'D', "100644", &blob(1), "d");
        record(&mut raw, 'A', "100644", &blob(1), "e");
        // Nothing past the head fits: the page still has its status.
        assert!(diff_page(&raw, None, 2, (0, MAX_PAGE - 1000)).is_none());
        let mut seen = [false; 5];
        for filled in (MAX_PAGE - 40_000..MAX_PAGE).step_by(500) {
            let Some((html, _, _)) = diff_page(&raw, None, 2, (0, filled)) else {
                continue;
            };
            let shown = html.matches("<section").count();
            if let Some(slot) = seen.get_mut(shown) {
                *slot = true;
            }
            if shown < 3 {
                let left = 4 - shown;
                let notice = format!(
                    "<p class=\"cut\">The changes of {left} more files are not shown: a page holds at most 2 MiB. <a href=\"?pr={}&amp;step=2&amp;file={}\">Open the first on its own page</a>, which links the next.</p>{ENDING}",
                    "0".repeat(64),
                    shown + 1
                );
                assert!(html.ends_with(&notice), "{shown}");
                // The diff stat's links still land.
                for file in shown + 1..=3 {
                    assert!(html.contains(&format!("<i id=\"f{file}\"></i>")));
                }
                assert!(html.ends_with(&format!("<i id=\"f5\"></i><i id=\"f4\"></i>{notice}")));
            }
            // So do both rename halves' file pages' links back.
            assert!(html.contains("id=\"f4\"") && html.contains("id=\"f5\""));
        }
        // The tiny rename never alone stops the page.
        assert_eq!(seen, [true, true, true, false, true]);
    }

    #[test]
    fn hunks_say_why_they_show_no_lines() {
        let admission = Alloc::UNLIMITED;
        let show = |old: &str, new: &str, budget: &mut stat::PageBudget| {
            let mut page = Page {
                admission: &admission,
                body: Vec::new(),
            };
            lines::hunks(&mut page, old.as_bytes(), new.as_bytes(), budget, 1).unwrap();
            String::from_utf8(page.body).unwrap()
        };
        let old: String = (0..2000).map(|i| format!("a{i}\n")).collect();
        let new: String = (0..2000).map(|i| format!("b{i}\n")).collect();
        assert_eq!(
            show(&old, &new, &mut later()),
            "<p>Large change. Its file page shows the changed region as one replacement.</p>"
        );
        let mut spent = later();
        spent.close();
        assert_eq!(show("a\n", "b\n", &mut spent), SPENT);
        assert_eq!(
            show("a\0", "b\0", &mut later()),
            "<p>Binary content. Inspect the blobs with the CLI.</p>"
        );
    }

    struct Broken;

    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_started_page_that_fails_ends_with_a_notice() {
        let admission = Alloc::UNLIMITED;
        let mut page = Page {
            admission: &admission,
            body: b"<p>head</p>".to_vec(),
        };
        let mut out = Vec::new();
        let mut stream = Stream::new(&mut out);
        stream.start(&mut page).ok().unwrap();
        assert_eq!(stream.sent(), 11);
        page.text("<section>done</section>").unwrap();
        stream
            .end(&page.body, Err(Failure::Io(crate::invalid())))
            .ok()
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.ends_with("\r\n\r\n<p>head</p><section>done</section><p class=\"cut\">This page stopped early: review unavailable. Reload it before deciding.</p></main></body></html>"), "{text}");
        // Once a write fails, nothing more is sent.
        let mut stream = Stream::new(Broken);
        assert!(stream.start(&mut page).is_err());
        assert!(stream.state == Sending::Failed);
        assert!(stream.start(&mut page).is_err());
    }

    /// Blobs of lines of CRs, each CR escaped to 15 bytes.
    struct Crs;

    impl Source for Crs {
        fn blob(&mut self, id: Id, _new: bool) -> Result<Vec<u8>, Failure> {
            let lines = |n: usize, line: &str| line.repeat(n).into_bytes();
            let cr = |n: usize, end: &str| format!("{}{end}", "\r".repeat(n));
            Ok(match id.as_bytes().first() {
                // A section of about 63 KiB, which stays buffered.
                Some(1) => lines(280, &cr(15, "\n")),
                // A change whose section alone just fits a page.
                Some(2) => lines(1, &cr(9000, "\n")),
                Some(3) => lines(4096, &cr(31, "\n")),
                // A change whose section alone passes a page.
                Some(4) => lines(1, &cr(75_000, "\n")),
                Some(5) => lines(1, &cr(75_000, "x\n")),
                _ => Vec::new(),
            })
        }
    }

    fn crs_page(raw: &[u8]) -> String {
        let admission = Alloc::UNLIMITED;
        let mut input = raw;
        let mut listing = Listing::read(&admission, Format::Sha1, &mut input)
            .ok()
            .unwrap();
        let mut counter = Counter::new(Format::Sha1, Crs, later());
        listing.measure(&admission, &mut counter).ok().unwrap();
        let mut page = Page {
            admission: &admission,
            body: Vec::new(),
        };
        let listed = diffstat(&mut page, &listing).unwrap();
        let mut out = Vec::new();
        let mut stream = Stream::new(&mut out);
        let key = Id::Sha256([0; 32]);
        let source = &mut counter.source;
        let ending = ENDING.as_bytes();
        full(
            &mut page,
            &listing,
            Format::Sha1,
            source,
            key,
            0,
            listed,
            ending,
            &mut stream,
        )
        .ok()
        .unwrap();
        stream.end(&page.body, Ok("")).ok().unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.len() <= MAX_PAGE + 1024, "{}", text.len());
        text
    }

    #[test]
    fn a_section_past_the_unsent_buffer_is_retried_alone_then_cut() {
        let mut raw = Vec::new();
        record(&mut raw, 'A', "100644", &blob(1), "small");
        line(
            &mut raw,
            ("100644", "100644"),
            (&blob(2), &blob(3)),
            'M',
            "wide",
        );
        let text = crs_page(&raw);
        assert!(!text.contains("Too large to show in a page"));
        assert_eq!(text.matches("<section").count(), 1);
        assert!(text.contains("The changes of 1 more file are not shown"));
        let link = "file=2\">Open the first on its own page</a>, which links the next.</p>";
        assert!(text.ends_with(&format!("{link}{ENDING}")));
    }

    #[test]
    fn a_section_past_a_whole_page_says_so() {
        let mut raw = Vec::new();
        line(
            &mut raw,
            ("100644", "100644"),
            (&blob(4), &blob(5)),
            'M',
            "huge",
        );
        record(&mut raw, 'A', "100644", &blob(1), "small");
        let text = crs_page(&raw);
        let note = "View file</a></h3><p>Too large to show in a page. Use the CLI.</p></section><section class=\"file\" id=\"f2\">";
        assert!(text.contains(note));
        assert!(text.ends_with(&format!("</pre></section>{ENDING}")));
    }
}
