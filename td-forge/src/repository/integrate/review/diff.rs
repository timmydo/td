//! Only replay output selects paths and object IDs.
use super::*;
use stat::Stat;
use td_git::object::{Commit, Committer};

#[derive(Clone, Copy)]
pub(super) struct FileChoice {
    pub(super) step: usize,
    pub(super) file: usize,
}

pub(super) fn parse(query: &str) -> Result<([u8; 32], Option<FileChoice>), Failure> {
    let tail = query.strip_prefix("ticket=").ok_or(Failure::Usage)?;
    let (token, choice) = match tail.split_once("&step=") {
        None => (tail, None),
        Some((id, s)) => {
            let (step, file) = s.split_once("&file=").ok_or(Failure::Usage)?;
            let step = usize::try_from(previous_number(step)?).map_err(|_| Failure::Usage)?;
            let file = usize::try_from(revision_number(file)?).map_err(|_| Failure::Usage)?;
            (id, Some(FileChoice { step, file }))
        }
    };
    Ok((checks::digest(token)?, choice))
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

#[derive(Clone, Copy)]
struct Side<'a> {
    mode: &'a str,
    id: &'a str,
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
struct Change<'a> {
    old: Side<'a>,
    new: Side<'a>,
    path: &'a [u8],
    status: &'static str,
}

impl<'a> Change<'a> {
    fn parse(header: &'a [u8], path: &'a [u8]) -> Result<Self, Failure> {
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

    fn describe(&self, page: &mut Page<'_, impl Reservations>, status: &str) -> Render {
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
}

fn field<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], Failure> {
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

/// A stat already counted for the combined diff, by both sides.
#[derive(Clone, Copy)]
struct Known<'a> {
    key: (&'a str, &'a str, &'a str, &'a str),
    stat: Stat,
}

fn key<'a>(change: &Change<'a>) -> (&'a str, &'a str, &'a str, &'a str) {
    (
        change.old.mode,
        change.old.id,
        change.new.mode,
        change.new.id,
    )
}

/// Counts one page's files under its budget. A commit that repeats a
/// combined change reuses that count instead of reading it again.
struct Counter<'a, S> {
    format: Format,
    source: S,
    budget: stat::PageBudget,
    known: Vec<Known<'a>>,
}

impl<'a, S: Source> Counter<'a, S> {
    fn new(format: Format, source: S, budget: stat::PageBudget) -> Self {
        Self {
            format,
            source,
            budget,
            known: Vec::new(),
        }
    }

    fn measure(
        &mut self,
        admission: &impl Reservations,
        change: &Change<'a>,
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
        if let Ok(i) = self.known.binary_search_by_key(&key(change), |k| k.key) {
            return Ok(self.known.get(i).ok_or_else(invalid)?.stat);
        }
        if !self.budget.open() {
            return Ok(Stat::Uncounted);
        }
        let Some(old) = self.read(old, false)? else {
            return Ok(Stat::Large);
        };
        let Some(new) = self.read(new, true)? else {
            return Ok(Stat::Large);
        };
        Ok(lines::count(admission, &old, &new, &mut self.budget)?)
    }

    fn read(&mut self, id: Option<Id>, new: bool) -> Result<Option<Vec<u8>>, Failure> {
        let Some(id) = id else {
            return Ok(Some(Vec::new()));
        };
        match self.source.blob(id, new) {
            Ok(bytes) => {
                self.budget.charge(bytes.len());
                Ok(Some(bytes))
            }
            // The readers' own work limits may be spent: count no more.
            Err(Failure::Pack(Error::Limit | Error::Exceeds(_))) => {
                self.budget.close();
                Ok(None)
            }
            Err(other) => Err(other),
        }
    }

    /// Keep the combined diff's counts for the commit lists.
    fn remember(
        &mut self,
        admission: &impl Reservations,
        combined: &Listing<'a>,
    ) -> Result<(), Failure> {
        for entry in combined.entries() {
            if entry.from.is_none() && entry.stat != Stat::Uncounted {
                let known = Known {
                    key: key(&entry.change),
                    stat: entry.stat,
                };
                td_alloc::push_in(admission, &mut self.known, known).map_err(Error::from)?;
            }
        }
        self.known.sort_unstable_by_key(|k| k.key);
        Ok(())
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
        counter: &mut Counter<'a, S>,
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

/// Escape a subject excerpt, ending it with an ellipsis where either
/// bound cuts it. Markers for CR and directional controls take 15
/// bytes each, so the escaped bound is what keeps a row small.
fn excerpt(page: &mut Page<'_, impl Reservations>, subject: &str) -> Render {
    let start = page.body.len();
    let n = subject.floor_char_boundary(SUBJECT_BYTES);
    let mut buf = [0; 4];
    for c in subject.get(..n).ok_or(Error::Limit)?.chars() {
        let mark = page.body.len();
        page.review_text(c.encode_utf8(&mut buf).as_bytes(), false)?;
        if page.body.len() - start > SUBJECT_ESCAPED {
            page.body.truncate(mark);
            return page.text("…");
        }
    }
    if n < subject.len() {
        page.text("…")?;
    }
    Ok(())
}

impl Entry<'_> {
    fn status(&self) -> &'static str {
        if self.from.is_some() {
            "Renamed"
        } else {
            self.change.status
        }
    }

    fn show(&self, page: &mut Page<'_, impl Reservations>, key: Id, step: usize) -> Render {
        let file = self.file;
        page.markup(format_args!(
            "<details class=\"file\" id=\"change{step}-{file}\"><summary>"
        ))?;
        if let Some((n, source)) = self.from {
            page.markup(format_args!("<bdi id=\"change{step}-{n}\">"))?;
            page.review_text(source.path, false)?;
            page.text("</bdi> → ")?;
        }
        page.text("<bdi>")?;
        page.review_text(self.change.path, false)?;
        page.text("</bdi> ")?;
        stat::badge(page, self.status(), self.stat)?;
        page.text("</summary><p>")?;
        self.change.describe(page, self.status())?;
        page.markup(format_args!(
            "</p><a href=\"?ticket={key}&amp;step={step}&amp;file={file}\">View file</a>"
        ))?;
        if let Some((n, _)) = self.from {
            page.markup(format_args!(
                " · <a href=\"?ticket={key}&amp;step={step}&amp;file={n}\">View old path</a>"
            ))?;
        }
        page.text("</details>")
    }
}

fn changes(
    page: &mut Page<'_, impl Reservations>,
    listing: &Listing<'_>,
    key: Id,
    step: usize,
) -> Render {
    let mut totals = stat::Totals::default();
    let mut omitted = 0usize;
    for entry in listing.entries() {
        totals.add(entry.stat);
        if omitted > 0 || page.body.len() >= SECTIONS_PAGE {
            omitted += 1;
        } else {
            entry.show(page, key, step)?;
        }
    }
    if omitted > 0 {
        let s = if omitted == 1 { "" } else { "s" };
        page.markup(format_args!(
            "<p>{omitted} more file{s} not shown. Use the CLI.</p>"
        ))?;
    }
    if totals.files == 0 {
        page.text("<p>No file changes.</p>")
    } else {
        totals.show(page)
    }
}

fn summary(
    page: &mut Page<'_, impl Reservations>,
    combined: &Listing<'_>,
    series: &[td_git::pack::Revision],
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
    if files != 0 {
        totals.show(page)?;
    }
    page.text("<ol>")?;
    for (i, revision) in series.iter().take(SERIES_LINKS).enumerate() {
        page.markup(format_args!(r##"<li><a href="#commit{}"><bdi>"##, i + 1))?;
        let subject = message(&revision.body)
            .ok()
            .and_then(|m| m.split('\n').next())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("(no text subject)");
        excerpt(page, subject)?;
        page.text("</bdi></a></li>")?;
    }
    page.text("</ol>")?;
    if commits > SERIES_LINKS {
        page.markup(format_args!(
            r##"<a href="#commit{}">{} more in series</a>"##,
            SERIES_LINKS + 1,
            commits - SERIES_LINKS
        ))?;
    }
    page.text(
        r##"</section><nav class="groups" aria-label="Review sections">
        <a href="#files">Files</a><a href="#series">Commits</a>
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
            r#"<a href="?ticket={key}&amp;step={step}&amp;file={}">Previous file</a>"#,
            file - 1
        ))?;
    }
    page.markup(format_args!(
        r#"<a href="?ticket={key}#change{step}-{file}">Back to review</a>"#
    ))?;
    if next {
        page.markup(format_args!(
            r#"<a href="?ticket={key}&amp;step={step}&amp;file={}">Next file</a>"#,
            file + 1
        ))?;
    } else {
        page.markup(format_args!(
            r#"<a href="?ticket={key}#decision">Decision</a>"#
        ))?;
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

pub(super) fn render<A: Reservations>(
    page: &mut Page<'_, A>,
    ticket: &Ticket,
    selected: Selected,
    key: Id,
    choice: Option<FileChoice>,
    drafts: Option<u64>,
) -> Result<(), Failure> {
    let pair = ticket.pair(selected)?;
    let who = Committer::parse(&ticket.who).ok_or_else(invalid)?;
    let admission = page.admission;
    pair.inspect(admission, |topic, onto| {
        let mut series = Vec::new();
        let mut raw = Vec::new();
        let base = topic
            .landing_review(
                onto,
                ticket.through,
                who,
                choice.map(|c| c.step),
                &mut series,
                &mut raw,
            )
            .map_err(|e| match e {
                td_git::pack::ReplayError::NoSelection if choice.is_some() => Failure::Usage,
                other => other.into(),
            })?;
        let last = series.last().ok_or_else(invalid)?;
        if last.id != ticket.result {
            return Err(Failure::CandidateMismatch);
        }
        let mut input = raw.as_slice();
        if let Some(choice) = choice {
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
            return Ok(());
        }
        let mut counter = Counter::new(
            ticket.format,
            Closures { topic, onto },
            stat::PageBudget::starting_now(),
        );
        let mut combined = Listing::read(admission, ticket.format, &mut input)?;
        combined.measure(admission, &mut counter)?;
        counter.remember(admission, &combined)?;
        summary(page, &combined, &series)?;
        let tree = Commit::parse(ticket.format, &last.body)
            .ok_or_else(invalid)?
            .tree;
        page.text("<h2 id=\"files\">All file changes</h2>")?;
        changes(page, &combined, key, 0)?;
        drop(combined);
        page.markup(format_args!(
            "<h2 id=\"series\">Commit series ({})</h2>",
            series.len()
        ))?;
        for (i, commit) in series.iter().enumerate() {
            let source = original(ticket.format, &mut input)?;
            heading(page, i + 1, source, commit, false)?;
            let mut listing = Listing::read(admission, ticket.format, &mut input)?;
            listing.measure(admission, &mut counter)?;
            changes(page, &listing, key, i + 1)?;
        }
        page.text("<details><summary>Source base and result tree</summary><dl>")?;
        page.markup(format_args!(
            "<dt>Source base</dt><dd><code>{base}</code></dd>"
        ))?;
        page.markup(format_args!(
            "<dt>Result tree</dt><dd><code>{tree}</code></dd></dl></details>"
        ))?;
        if !input.is_empty() {
            return Err(invalid().into());
        }
        Ok(())
    })
}

fn original(format: Format, input: &mut &[u8]) -> Result<Id, Failure> {
    let source = std::str::from_utf8(field(input)?).map_err(|_| invalid())?;
    Ok(Id::from_hex(format, source).ok_or_else(invalid)?)
}

fn heading(
    page: &mut Page<'_, impl Reservations>,
    step: usize,
    source: Id,
    commit: &td_git::pack::Revision,
    single: bool,
) -> Render {
    let tag = if single { "h2" } else { "h3" };
    let (headers, message) = commit_parts(&commit.body)?;
    page.markup(format_args!(
        "<{tag} id=\"commit{step}\">Commit {step}</{tag}>"
    ))?;
    if single {
        page.text("<details><summary>Commit message</summary>")?;
    }
    // HTML drops a leading line feed immediately following <pre>.
    page.text("<pre class=\"commit\"><span>")?;
    page.review_text(message, true)?;
    page.text("</span></pre>")?;
    if single {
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
        let show = |s: &str| rendered(|page| Ok(excerpt(page, s)?));
        assert_eq!(show(&"a".repeat(96)), "a".repeat(96));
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
            summary(page, &combined, &series)
        });
        let (_, list) = html.split_once("<ol>").unwrap();
        let (list, rest) = list.split_once("</ol>").unwrap();
        assert_eq!(list.matches("<li>").count(), 200);
        assert_eq!(list.matches("…</bdi>").count(), 200);
        assert!(list.len() <= 60 << 10, "{}", list.len());
        assert!(rest.starts_with(r##"<a href="#commit201">1 more in series</a>"##));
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

    #[test]
    fn file_sections_escape_untrusted_paths_without_script() {
        let mut raw = Vec::new();
        record(&mut raw, 'D', "120000", &blob(1), "<old>&\"");
        record(&mut raw, 'A', "120000", &blob(1), "new\u{202e}<script>");
        let admission = Alloc::UNLIMITED;
        let mut input = raw.as_slice();
        let listing = Listing::read(&admission, Format::Sha1, &mut input)
            .ok()
            .unwrap();
        let mut page = Page {
            admission: &admission,
            body: Vec::new(),
        };
        changes(&mut page, &listing, Id::Sha256([0; 32]), 3).unwrap();
        let html = String::from_utf8(page.body).unwrap();
        assert!(!html.contains("<script") && !html.contains("<old>"));
        assert!(html.starts_with(r#"<details class="file" id="change3-2"><summary><bdi id="change3-1">&lt;old&gt;&amp;&quot;</bdi> → <bdi>new<em>U+202E</em>&lt;script&gt;</bdi> <span class="stat">renamed "#));
        assert!(html.contains("</summary><p>Renamed · symlink</p>"));
        assert!(html.contains("step=3&amp;file=2\">View file</a>"));
        assert!(html.contains("step=3&amp;file=1\">View old path</a></details>"));
        // Unmeasured, the stat says so rather than guessing.
        assert!(html.contains("not counted</span>"));
        assert_eq!(html.matches("<details").count(), 1);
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

    /// Measure and render the combined list then each commit's, as a
    /// ticket page does, returning each list's HTML and the reads.
    fn lists(
        raws: &[Vec<u8>],
        limit: Option<u8>,
        budget: stat::PageBudget,
    ) -> (Vec<String>, usize) {
        let admission = Alloc::UNLIMITED;
        let limit = limit.map(|n| Id::Sha1([n; 20]));
        let mut counter = Counter::new(Format::Sha1, Fake { reads: 0, limit }, budget);
        let mut out = Vec::new();
        for (step, raw) in raws.iter().enumerate() {
            let mut input = raw.as_slice();
            let mut listing = Listing::read(&admission, Format::Sha1, &mut input)
                .ok()
                .unwrap();
            listing.measure(&admission, &mut counter).ok().unwrap();
            if step == 0 {
                counter.remember(&admission, &listing).ok().unwrap();
            }
            let mut page = Page {
                admission: &admission,
                body: Vec::new(),
            };
            changes(&mut page, &listing, Id::Sha256([0; 32]), step).unwrap();
            out.push(String::from_utf8(page.body).unwrap());
        }
        (out, counter.source.reads)
    }

    fn stat_of(path: &str, stat: &str) -> String {
        format!(r#"<bdi>{path}</bdi> <span class="stat">{stat}</span></summary>"#)
    }

    fn lines_of(added: u32, removed: u32) -> String {
        format!(r#"<b class="add">+{added}</b> <b class="del">−{removed}</b>"#)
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
        let (html, reads) = lists(&[raw], None, later());
        let html = html.first().unwrap();
        assert_eq!(reads, 3);
        for value in [
            format!(
                "{}<p>Modified · regular file → executable</p>",
                stat_of("mode", &lines_of(0, 0))
            ),
            stat_of("module", "added submodule"),
            format!(
                "{}<p>Type changed · regular file → submodule</p>",
                stat_of("swap", &format!("type changed {}", lines_of(0, 2)))
            ),
            stat_of("text", &lines_of(3, 2)),
            "4 files changed, 3 insertions(+), 4 deletions(−)</p>".to_owned(),
        ] {
            assert!(html.contains(&value), "{value}\n{html}");
        }
    }

    #[test]
    fn reader_limits_and_a_closed_budget_carry_into_commit_lists() {
        let mut combined = Vec::new();
        line(
            &mut combined,
            ("100644", "100644"),
            (&blob(4), &blob(5)),
            'M',
            "big",
        );
        line(
            &mut combined,
            ("100644", "100644"),
            (&blob(2), &blob(3)),
            'M',
            "text",
        );
        line(
            &mut combined,
            ("100644", "100755"),
            (&blob(1), &blob(1)),
            'M',
            "mode",
        );
        let mut first = Vec::new();
        line(
            &mut first,
            ("100644", "100644"),
            (&blob(6), &blob(7)),
            'M',
            "other",
        );
        let mut second = Vec::new();
        line(
            &mut second,
            ("100644", "100644"),
            (&blob(2), &blob(3)),
            'M',
            "text",
        );
        let (html, reads) = lists(&[combined, first, second], Some(4), later());
        assert_eq!(reads, 1);
        let [combined, first, second]: &[String; 3] = html.as_slice().try_into().unwrap();
        assert!(combined.contains(&stat_of("big", "large")));
        assert!(combined.contains(&stat_of("text", "not counted")));
        assert!(combined.contains(&stat_of("mode", &lines_of(0, 0))));
        assert!(combined.ends_with(
            "3 files changed, 0 insertions(+), 0 deletions(−) · lines not counted for 2 files</p>"
        ));
        let one =
            "1 file changed, 0 insertions(+), 0 deletions(−) · lines not counted for 1 file</p>";
        assert!(first.contains(&stat_of("other", "not counted")) && first.ends_with(one));
        assert!(second.contains(&stat_of("text", "not counted")) && second.ends_with(one));
    }

    #[test]
    fn commit_lists_reuse_combined_counts() {
        let mut combined = Vec::new();
        line(
            &mut combined,
            ("100644", "100644"),
            (&blob(2), &blob(3)),
            'M',
            "text",
        );
        let (html, reads) = lists(&[combined.clone(), combined], None, later());
        assert_eq!(reads, 2);
        for list in &html {
            assert!(list.contains(&stat_of("text", &lines_of(3, 2))), "{list}");
        }
    }

    #[test]
    fn sections_give_way_to_one_line_past_their_page_share() {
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
        let admission = Alloc::UNLIMITED;
        let mut input = raw.as_slice();
        let mut listing = Listing::read(&admission, Format::Sha1, &mut input)
            .ok()
            .unwrap();
        let mut counter = Counter::new(
            Format::Sha1,
            Fake {
                reads: 0,
                limit: None,
            },
            later(),
        );
        listing.measure(&admission, &mut counter).ok().unwrap();
        for (filled, shown, rest) in [
            (SECTIONS_PAGE, 0, "2 more files not shown"),
            (SECTIONS_PAGE - 1, 1, "1 more file not shown"),
        ] {
            let mut page = Page {
                admission: &admission,
                body: vec![b' '; filled],
            };
            changes(&mut page, &listing, Id::Sha256([0; 32]), 0).unwrap();
            let html = String::from_utf8(page.body).unwrap();
            assert_eq!(html.matches("<details").count(), shown);
            assert!(html.contains(&format!("<p>{rest}. Use the CLI.</p>")));
            assert!(html.ends_with("2 files changed, 0 insertions(+), 0 deletions(−)</p>"));
        }
    }
}
