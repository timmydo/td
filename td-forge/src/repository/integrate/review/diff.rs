//! Only replay output selects paths and object IDs.
use super::*;
use stat::Stat;
use td_encoding::visible::{parts, Part};
use td_git::object::{Commit, Committer};
pub(super) mod push;

#[derive(Clone, Copy)]
pub(super) struct FileChoice {
    pub(super) step: usize,
    pub(super) file: usize,
}

/// Whose changes a page shows: those of a prepared PR, or of a push as it is.
#[derive(Clone, Copy)]
pub(super) enum Of {
    Pr(Id),
    Push(u64),
}

impl std::fmt::Display for Of {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pr(key) => write!(f, "pr={key}"),
            Self::Push(revision) => write!(f, "push={revision}"),
        }
    }
}

impl Of {
    /// The link from a commit's or file's page to the whole.
    fn back(self) -> &'static str {
        match self {
            Self::Pr(_) => "Back to PR",
            Self::Push(_) => "Back to all changes",
        }
    }

    /// The link on from the last page to the decision, which only a PR has.
    fn decide(self, page: &mut Page<'_, impl Reservations>) -> Render {
        match self {
            Self::Pr(_) => page.markup(format_args!(r#"<a href="?{self}#decision">Decision</a>"#)),
            Self::Push(_) => Ok(()),
        }
    }
}

/// What a PR query selects: the PR page, one commit's page or one
/// file's page.
#[derive(Clone, Copy)]
pub(super) enum View {
    Pr,
    Commit(usize),
    File(FileChoice, lines::View),
}

pub(super) fn parse(query: &str) -> Result<([u8; 32], View), Failure> {
    let tail = query.strip_prefix("pr=").ok_or(Failure::Usage)?;
    let (id, view) = View::parse(tail)?;
    Ok((checks::digest(id)?, view))
}

impl View {
    /// What names the PR or push, and what of it to show.
    fn parse(tail: &str) -> Result<(&str, Self), Failure> {
        let number = |s: &str| usize::try_from(revision_number(s)?).map_err(|_| Failure::Usage);
        if let Some((id, s)) = tail.split_once("&step=") {
            let (step, rest) = s.split_once("&file=").ok_or(Failure::Usage)?;
            let step = usize::try_from(previous_number(step)?).map_err(|_| Failure::Usage)?;
            let (file, view) = file_view(rest)?;
            return Ok((id, Self::File(FileChoice { step, file }, view)));
        }
        Ok(match tail.split_once("&commit=") {
            Some((id, n)) => (id, Self::Commit(number(n)?)),
            None => (tail, Self::Pr),
        })
    }
}

/// `FILE` and what of it to show.
pub(super) fn file_view(value: &str) -> Result<(usize, lines::View), Failure> {
    let end = value.find('&').unwrap_or(value.len());
    let (file, view) = value.split_at_checked(end).ok_or(Failure::Usage)?;
    let file = usize::try_from(revision_number(file)?).map_err(|_| Failure::Usage)?;
    Ok((file, lines::View::parse(view)?))
}

impl<A: Reservations> Page<'_, A> {
    pub(super) fn review_text(&mut self, bytes: &[u8], source: bool) -> Render {
        for (i, part) in bytes.split(|&b| b == b'\r').enumerate() {
            if i != 0 {
                self.mark('\r')?;
            }
            self.plain_text(part, source)?;
        }
        Ok(())
    }

    /// `escape` for text a person wrote, with a mark for each character
    /// its reader would not see. For element content only: an attribute
    /// and a text area hold no markup.
    pub(super) fn plain_text(&mut self, bytes: &[u8], source: bool) -> Render {
        let Ok(text) = std::str::from_utf8(bytes) else {
            return self.escape(bytes, source);
        };
        for part in parts(text) {
            match part {
                Part::Text(text) => self.escape(text.as_bytes(), source)?,
                Part::Hidden(c) => self.mark(c)?,
            }
        }
        Ok(())
    }

    pub(super) fn mark(&mut self, c: char) -> Render {
        self.markup(format_args!("<em>U+{:04X}</em>", u32::from(c)))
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

    fn read(
        &self,
        format: Format,
        source: &mut impl Source,
        new: bool,
    ) -> Result<Vec<u8>, Failure> {
        match self.blob(format)? {
            Some(id) => source.blob(id, new),
            None => Ok(Vec::new()),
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

    /// One file's page: what became of the file, the part of its changes
    /// that `view` chooses, and its modes and blobs. `read` gives both sides,
    /// or nothing where the forge has them no more. Says whether it shows
    /// lines, which a comment can name.
    pub(super) fn show(
        &self,
        page: &mut Page<'_, impl Reservations>,
        place: &files::Place,
        view: lines::View,
        read: impl FnOnce() -> Result<Option<(Vec<u8>, Vec<u8>)>, Failure>,
    ) -> Result<bool, Failure> {
        page.text("<h2 class=\"path\"><bdi>")?;
        page.review_text(self.path, false)?;
        page.text("</bdi></h2>")?;
        place.about(page)?;
        self.describe(page, self.status)?;
        let module = |side: Side<'_>| matches!(side.mode, "000000" | "160000");
        if module(self.old) && module(self.new) {
            page.text("</p>")?;
            self.submodule(page)?;
            return Ok(false);
        }
        if self.old.id == self.new.id {
            page.text("</p><p>No content change.</p>")?;
            self.details(page)?;
            return Ok(false);
        }
        let Some((old, new)) = read()? else {
            page.text("</p>")?;
            self.submodule(page)?;
            page.text("<p>Not compared: the forge no longer holds the text you approved, or it was too large to keep. The PR shows the file against main.</p>")?;
            return Ok(false);
        };
        let compared = lines::compare(page.admission, &old, &new)?;
        page.text(" ")?;
        stat::badge(page, "", compared.stat())?;
        page.text("</p>")?;
        self.submodule(page)?;
        let shown = compared.show(page, place.file, view)?;
        self.details(page)?;
        Ok(shown)
    }

    fn details(&self, page: &mut Page<'_, impl Reservations>) -> Render {
        page.markup(format_args!("<details><summary>File details</summary><dl><dt>Before &middot; {}</dt><dd><code>{}</code></dd><dt>After &middot; {}</dt><dd><code>{}</code></dd></dl></details>",self.old.mode,self.old.id,self.new.mode,self.new.id))
    }

    /// Both sides' submodule IDs, when either side is one: they are the
    /// change.
    fn submodule(&self, page: &mut Page<'_, impl Reservations>) -> Render {
        if self.old.mode != "160000" && self.new.mode != "160000" {
            return Ok(());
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
        ))
    }
}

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

/// An exact rename shows the move, which agrees with its +0 −0 in the list,
/// and takes no line comments.
fn renamed(
    page: &mut Page<'_, impl Reservations>,
    place: &files::Place,
    change: Change<'_>,
    other: Change<'_>,
) -> Render {
    let (from, to) = if change.status == "Added" {
        (other, change)
    } else {
        (change, other)
    };
    page.text("<h2 class=\"path\"><bdi>")?;
    page.review_text(from.path, false)?;
    page.text("</bdi> → <bdi>")?;
    page.review_text(to.path, false)?;
    page.text("</bdi></h2>")?;
    place.about(page)?;
    to.describe(page, "Renamed")?;
    page.markup(format_args!(
        "</p><p>No content change.</p><details><summary>File details</summary><dl><dt>Mode</dt><dd><code>{}</code></dd><dt>Blob</dt><dd><code>{}</code></dd></dl></details>",
        to.new.mode, to.new.id
    ))
}

// Pair exact renames only in a diff of at most this many records.
const RENAME_LIMIT: usize = 4096;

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
            return Ok(Stat::Unread);
        };
        let Some(new) = fetch(&mut self.source, &mut self.budget, new, true)? else {
            return Ok(Stat::Unread);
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
    from: Option<Change<'a>>,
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
            Some(j) => Some(*self.records.get(j)?),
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

    /// A change and the one that an exact rename makes a pair with it.
    fn chosen(&self, file: usize) -> Result<(Change<'a>, Option<Change<'a>>), Failure> {
        let i = file.checked_sub(1).ok_or(Failure::Usage)?;
        let change = *self.records.get(i).ok_or(Failure::Usage)?;
        let partner = match self.partner.get(i).copied().flatten() {
            Some(j) => Some(*self.records.get(j).ok_or_else(invalid)?),
            None => None,
        };
        Ok((change, partner))
    }

    /// Where a file is in the list. Both halves of a rename are at its one
    /// row.
    fn place(&self, file: lines::File) -> files::Place {
        let i = file.number().saturating_sub(1);
        let row = match (self.entry(i), self.partner.get(i).copied().flatten()) {
            (None, Some(j)) => j + 1,
            _ => file.number(),
        };
        let mut place = files::Place {
            file: file.beside(row),
            at: 1,
            of: 0,
            before: None,
            after: None,
        };
        for entry in self.entries() {
            place.of += 1;
            if entry.file < row {
                place.at += 1;
                place.before = Some(entry.file);
            } else if entry.file > row {
                place.after.get_or_insert(entry.file);
            }
        }
        place
    }

    /// The files with their sizes, each leading to its page.
    fn list(&self, page: &mut Page<'_, impl Reservations>, of: Of, step: usize) -> Render {
        page.text("<h2 id=\"files\">Files</h2>")?;
        let mut list = files::List::default();
        for Entry {
            file,
            change,
            from,
            stat,
        } in self.entries()
        {
            let file = lines::File::In { of, step, file };
            list.row(page, file, &change, from.map(|c| c.path), stat)?;
        }
        list.end(page)
    }
}

/// The path of each change of a raw diff.
pub(super) fn each_path<'a>(
    mut raw: &'a [u8],
    mut visit: impl FnMut(&'a [u8]) -> Result<(), Failure>,
) -> Result<(), Failure> {
    while raw.starts_with(b":") {
        visit(Change::parse(field(&mut raw)?, field(&mut raw)?)?.path)?;
    }
    Ok(())
}

/// The totals that a raw diff's list of files ends with. The reader holds
/// both sides.
pub(super) fn count<A: Reservations>(
    admission: &A,
    format: Format,
    reader: &mut Reader<'_, A>,
    mut raw: &[u8],
    budget: &mut stat::PageBudget,
) -> Result<stat::Totals, Failure> {
    let mut listing = Listing::read(admission, format, &mut raw)?;
    let mut counter = Counter::new(format, push::Closure(reader), *budget);
    listing.measure(admission, &mut counter)?;
    *budget = counter.budget;
    let mut totals = stat::Totals::default();
    for entry in listing.entries() {
        totals.add(entry.stat);
    }
    Ok(totals)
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
/// ellipsis and answering true where either cuts it. A mark for a CR or
/// an invisible character takes up to 16 bytes, so the escaped bound is
/// what keeps the output small.
fn clip(
    page: &mut Page<'_, impl Reservations>,
    text: &str,
    raw: usize,
    escaped: usize,
    source: bool,
) -> Result<bool, Error> {
    let start = page.body.len();
    let mut left = raw;
    let mut one = [0; 4];
    // The whole text decides what is marked, so a cut changes no mark.
    for part in parts(text) {
        let (piece, hidden) = match part {
            Part::Text(piece) => (piece, false),
            Part::Hidden(c) => (&*c.encode_utf8(&mut one), true),
        };
        let mut buf = [0; 4];
        for c in piece.chars() {
            let before = page.body.len();
            let fits = c.len_utf8() <= left;
            if fits && (hidden || c == '\r') {
                page.mark(c)?;
            } else if fits {
                page.escape(c.encode_utf8(&mut buf).as_bytes(), source)?;
            }
            if !fits || page.body.len() - start > escaped {
                page.body.truncate(before);
                page.text("…")?;
                return Ok(true);
            }
            left -= c.len_utf8();
        }
    }
    Ok(false)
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
}

fn summary(
    page: &mut Page<'_, impl Reservations>,
    combined: &Listing<'_>,
    series: &[td_git::pack::Revision],
    key: Of,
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
        let old = entry.from.map_or(entry.change.old.mode, |c| c.old.mode);
        let modes = [old, entry.change.new.mode];
        links += usize::from(modes.contains(&"120000"));
        modules += usize::from(modes.contains(&"160000"));
        executable += usize::from(old != "100755" && entry.change.new.mode == "100755");
    }
    let files = totals.files;
    let commits = series.len();
    // A push's page says above what it is compared with.
    let against = match key {
        Of::Pr(_) => " against main",
        Of::Push(_) => "",
    };
    let plural = |n| if n == 1 { "" } else { "s" };
    page.markup(format_args!(
        r#"<section class="overview" aria-label="Change summary"><strong>{commits} commit{} · {files} file{}{against}</strong>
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
    page.text(
        r##"</section><nav class="groups" aria-label="Review sections">
        <a href="#commits">Commits</a>"##,
    )?;
    if let Of::Pr(_) = key {
        page.text(
            r##"
        <a href="#checks">Checks</a><a href="#decision">Decision</a>"##,
        )?;
    }
    Ok(page.text("</nav>")?)
}

/// A commit's subject and the rest of its message, if it is text.
fn message_parts(revision: &td_git::pack::Revision) -> Option<(&str, &str)> {
    let message = message(&revision.body).ok()?;
    Some(message.split_once('\n').unwrap_or((message, "")))
}

fn commits(
    page: &mut Page<'_, impl Reservations>,
    series: &[td_git::pack::Revision],
    key: Of,
) -> Render {
    page.text("<h2 id=\"commits\">Commits</h2><section class=\"overview\"><ol>")?;
    let commits = series.len();
    let mut room = MESSAGES_ESCAPED;
    for (i, revision) in series.iter().take(SERIES_LINKS).enumerate() {
        page.markup(format_args!(
            r#"<li><a href="?{key}&amp;commit={}"><bdi>"#,
            i + 1
        ))?;
        let parts = message_parts(revision);
        let cut = excerpt(page, subject(parts.map(|(subject, _)| subject)))?;
        page.text("</bdi></a>")?;
        match (parts, message(&revision.body)) {
            // What the row cuts off the subject is not lost from the page.
            (Some((_, body)), Ok(whole)) => {
                rest(
                    page,
                    if cut { whole } else { body },
                    commits == 1,
                    &mut room,
                )?;
            }
            _ => page.text("<p>The message is not plain text: see the commit's page.</p>")?,
        }
        page.text("</li>")?;
    }
    page.text("</ol>")?;
    if commits > SERIES_LINKS {
        page.markup(format_args!(
            r#"<a href="?{key}&amp;commit={}">{} more in series</a>"#,
            SERIES_LINKS + 1,
            commits - SERIES_LINKS
        ))?;
    }
    page.text("</section>")
}

/// The commit whose change to a file its page shows.
fn of_commit(
    page: &mut Page<'_, impl Reservations>,
    key: Of,
    step: usize,
    revision: &td_git::pack::Revision,
) -> Render {
    page.markup(format_args!(
        r#"<p class="about"><a href="?{key}&amp;commit={step}">Commit {step}: <bdi>"#
    ))?;
    let _cut = excerpt(page, subject(message_parts(revision).map(|(s, _)| s)))?;
    page.text("</bdi></a></p>")
}

/// The way from one file to the others, after its changes. The last one
/// leads on to the next commit or to the decision, away from where the next
/// file was, so that no tap too many lands there.
fn file_links(
    page: &mut Page<'_, impl Reservations>,
    key: Of,
    step: usize,
    commits: usize,
    place: &files::Place,
) -> Render {
    if place.after.is_none() {
        let next = (1..commits).contains(&step);
        if next || matches!(key, Of::Pr(_)) {
            page.text(r#"<nav class="groups" aria-label="After the last file">"#)?;
            if next {
                page.markup(format_args!(
                    r#"<a href="?{key}&amp;commit={}">Next commit</a>"#,
                    step + 1
                ))?;
            } else {
                key.decide(page)?;
            }
            page.text("</nav>")?;
        }
    }
    place.bar(page)
}

fn commit_links(
    page: &mut Page<'_, impl Reservations>,
    key: Of,
    step: usize,
    count: usize,
) -> Render {
    page.text(r#"<nav class="groups" aria-label="Commit navigation">"#)?;
    if step > 1 {
        page.markup(format_args!(
            r#"<a href="?{key}&amp;commit={}">Previous commit</a>"#,
            step - 1
        ))?;
    }
    page.markup(format_args!(r#"<a href="?{key}">{}</a>"#, key.back()))?;
    if step < count {
        page.markup(format_args!(
            r#"<a href="?{key}&amp;commit={}">Next commit</a>"#,
            step + 1
        ))?;
    } else {
        key.decide(page)?;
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
        let listing = Listing::read(admission, ticket.format, &mut input)?;
        let (change, partner) = listing.chosen(choice.file)?;
        if partner.is_some() || change.old.id == change.new.id || change.path.len() > path.len() {
            return Err(Failure::Usage);
        }
        let mut source = Closures { topic, onto };
        let old = change.old.read(ticket.format, &mut source, false)?;
        let new = change.new.read(ticket.format, &mut source, true)?;
        let (before, after) = lines::pair(&old, &new).map_err(|_| Failure::Usage)?;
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

/// One file's page: the selected change with line numbers, then the way to
/// the next file. Says whether a comment can name its lines.
#[allow(clippy::too_many_arguments)]
fn one_file(
    page: &mut Page<'_, impl Reservations>,
    listing: &Listing<'_>,
    format: Format,
    source: &mut impl Source,
    key: Of,
    choice: FileChoice,
    view: lines::View,
    series: &[td_git::pack::Revision],
) -> Result<bool, Failure> {
    let FileChoice { step, file } = choice;
    if let Some(i) = step.checked_sub(1) {
        of_commit(page, key, step, series.get(i).ok_or(Failure::Usage)?)?;
    }
    let (change, partner) = listing.chosen(file)?;
    let place = listing.place(lines::File::In {
        of: key,
        step,
        file,
    });
    let shown = if let Some(other) = partner {
        renamed(page, &place, change, other)?;
        false
    } else {
        change.show(page, &place, view, || {
            let old = change.old.read(format, source, false)?;
            Ok(Some((old, change.new.read(format, source, true)?)))
        })?
    };
    file_links(page, key, step, series.len(), &place)?;
    Ok(shown && change.path.len() <= feedback::PATH_LIMIT)
}

/// One file's page of a PR, where line comments are drafted.
pub(super) fn file<A: Reservations>(
    page: &mut Page<'_, A>,
    ticket: &Ticket,
    selected: Selected,
    key: Id,
    choice: FileChoice,
    view: lines::View,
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
        if choice.step != 0 {
            original(ticket.format, &mut input)?;
        }
        let commentable = one_file(
            page,
            &Listing::read(admission, ticket.format, &mut input)?,
            ticket.format,
            &mut Closures { topic, onto },
            Of::Pr(key),
            choice,
            view,
            &series,
        )?;
        if let Some(count) = drafts.filter(|_| commentable) {
            feedback::form(page, key, choice, count)?;
        }
        Ok(())
    })
}

/// Which listed files the replay merged by lines, in words; none if it merged
/// no file.
fn combined<A: Reservations>(
    admission: &A,
    format: Format,
    listing: &Listing<'_>,
    topic: &Reader<'_, A>,
) -> Result<Option<Vec<u8>>, Error> {
    const NAMED: usize = 3;
    if !topic.merged_text() {
        return Ok(None);
    }
    let merged = |c: &&Change<'_>| {
        let id = c.new.blob(format).ok().flatten();
        id.is_some_and(|id| topic.merged_blob(id))
    };
    let files = || listing.records.iter().filter(merged);
    let count = files().count();
    let mut words = Page {
        admission,
        body: Vec::new(),
    };
    if count == 0 {
        words.text("some of the same files")?;
    }
    for (at, change) in files().take(NAMED).enumerate() {
        words.text(match at {
            0 => "",
            _ if at + 1 == count => " and ",
            _ => ", ",
        })?;
        words.text("<bdi>")?;
        words.review_text(change.path, false)?;
        words.text("</bdi>")?;
    }
    match count.saturating_sub(NAMED) {
        0 => (),
        1 => words.text(" and 1 more file")?,
        n => words.markup(format_args!(" and {n} more files"))?,
    }
    Ok(Some(words.body))
}

/// The PR page from its change summary on: the files with their sizes, the
/// commits, the replay's source base and `tail`.
pub(super) fn pr<A: Reservations>(
    page: &mut Page<'_, A>,
    ticket: &Ticket,
    selected: Selected,
    key: Id,
    tail: impl FnOnce(&mut Page<'_, A>, &mut Reader<'_, A>, Option<Vec<u8>>) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let pair = ticket.pair(selected)?;
    let who = Committer::parse(&ticket.who).ok_or_else(invalid)?;
    let admission = page.admission;
    let key = Of::Pr(key);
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
        listing.list(page, key, 0)?;
        commits(page, &series, key)?;
        page.markup(format_args!(
            "<details><summary>Source base and result tree</summary><dl><dt>Source base</dt><dd><code>{base}</code></dd><dt>Result tree</dt><dd><code>{tree}</code></dd></dl></details>"
        ))?;
        let merged = combined(admission, ticket.format, &listing, counter.source.topic)?;
        tail(page, counter.source.onto, merged)
    })
}

/// One commit's page: its message and its files against its parent in the
/// replay.
pub(super) fn commit<A: Reservations>(
    page: &mut Page<'_, A>,
    ticket: &Ticket,
    selected: Selected,
    key: Id,
    step: usize,
) -> Result<(), Failure> {
    let pair = ticket.pair(selected)?;
    let who = Committer::parse(&ticket.who).ok_or_else(invalid)?;
    let admission = page.admission;
    let key = Of::Pr(key);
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
        heading(page, step, Some(source), commit)?;
        listing.list(page, key, step)?;
        Ok(commit_links(page, key, step, series.len())?)
    })
}

fn original(format: Format, input: &mut &[u8]) -> Result<Id, Failure> {
    let source = std::str::from_utf8(field(input)?).map_err(|_| invalid())?;
    Ok(Id::from_hex(format, source).ok_or_else(invalid)?)
}

/// A commit's message, then its IDs and headers in details. `source` is the
/// pushed commit that a replay made it from.
fn heading(
    page: &mut Page<'_, impl Reservations>,
    step: usize,
    source: Option<Id>,
    commit: &td_git::pack::Revision,
) -> Render {
    let (headers, message) = commit_parts(&commit.body)?;
    page.markup(format_args!("<h2 id=\"commit{step}\">Commit {step}</h2>"))?;
    // HTML drops a leading line feed immediately following <pre>.
    page.text("<pre class=\"commit\"><span>")?;
    page.review_text(message, true)?;
    page.text("</span></pre>")?;
    page.text("<details><summary>Commit details</summary><dl>")?;
    let name = match source {
        Some(source) => {
            page.markup(format_args!(
                "<dt>Submitted</dt><dd><code>{source}</code></dd>"
            ))?;
            "Proposed"
        }
        None => "Commit",
    };
    page.markup(format_args!(
        "<dt>{name}</dt><dd><code>{}</code></dd></dl>",
        commit.id
    ))?;
    page.text("<pre class=\"commit\">")?;
    page.review_text(headers, true)?;
    page.text("</pre></details>")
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

pub(super) fn message(body: &[u8]) -> Result<&str, Error> {
    let (_, message) = commit_parts(body)?;
    std::str::from_utf8(message)
        .ok()
        .filter(|m| !m.contains('\0'))
        .ok_or(Error::Limit)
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
        assert_eq!(show("a\u{200b}b"), "a<em>U+200B</em>b");
        // Cut inside an emoji, whose joiner is still the emoji's.
        let emoji = format!("{}👩\u{200d}💻", "a".repeat(90));
        assert_eq!(show(&emoji), format!("{}👩…", "a".repeat(90)));
        let emoji = format!("{}👩\u{200d}💻", "a".repeat(89));
        assert_eq!(show(&emoji), format!("{}👩\u{200d}…", "a".repeat(89)));
    }

    #[test]
    fn invisible_characters_are_marked_and_joined_writing_is_not() {
        let show = |s: &str| rendered(|page| Ok(page.review_text(s.as_bytes(), true)?));
        assert_eq!(
            show("fn\u{200b} x\u{fe0f}(\"\u{e0068}\u{e0069}\u{ad}\u{202e}\")\r"),
            "fn<em>U+200B</em> x<em>U+FE0F</em>(&quot;<em>U+E0068</em><em>U+E0069</em>\
             <em>U+00AD</em><em>U+202E</em>&quot;)<em>U+000D</em>"
        );
        for kept in ["👩🏽\u{200d}💻 ❤\u{fe0f}", "می\u{200c}خواهم", "e\u{301}"] {
            assert_eq!(show(kept), kept);
        }
    }

    #[test]
    fn two_hundred_worst_case_subjects_fit_the_list_budget() {
        let worst = [
            format!("x{}", "\r".repeat(95)),
            "\u{061c}".repeat(48),
            "\u{202e}".repeat(32),
            "\u{e0041}".repeat(24),
            "\"".repeat(96),
        ];
        let series: Vec<Revision> = (0..201)
            .map(|i| Revision {
                id: Id::Sha1([0; 20]),
                body: format!("tree 0\n\n{}\n\nbody", worst.get(i % 5).unwrap()).into_bytes(),
            })
            .collect();
        let html = rendered(|page| Ok(commits(page, &series, KEY)?));
        let (_, list) = html.split_once("<ol>").unwrap();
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
            rendered(|page| Ok(commits(page, &series, KEY)?))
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
            .map(|e| {
                let partner = listing.partner.get(e.file - 1).copied().flatten();
                (e.file, partner.map(|j| j + 1))
            })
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

    const KEY: Of = Of::Pr(Id::Sha256([0; 32]));

    fn in_diff(step: usize, file: usize) -> lines::File {
        let of = KEY;
        lines::File::In { of, step, file }
    }

    /// The list of a diff's files as a page shows it past `filled` bytes, and
    /// the reads that counting took.
    fn listed(raw: &[u8], limit: Option<u8>, step: usize, filled: usize) -> (String, usize) {
        let admission = Alloc::UNLIMITED;
        let limit = limit.map(|n| Id::Sha1([n; 20]));
        let mut counter = Counter::new(Format::Sha1, Fake { reads: 0, limit }, later());
        let mut input = raw;
        let mut listing = Listing::read(&admission, Format::Sha1, &mut input)
            .ok()
            .unwrap();
        assert!(input.is_empty());
        listing.measure(&admission, &mut counter).ok().unwrap();
        let html = rendered(|page| {
            page.body.resize(filled, b' ');
            Ok(listing.list(page, KEY, step)?)
        });
        (html.trim_start().to_owned(), counter.source.reads)
    }

    /// One file's page below the site's own head.
    fn shown(raw: &[u8], choice: FileChoice, series: &[Revision]) -> String {
        rendered(|page| {
            let mut input = raw;
            let listing = Listing::read(page.admission, Format::Sha1, &mut input)?;
            let mut source = Fake {
                reads: 0,
                limit: None,
            };
            let (format, view) = (Format::Sha1, lines::View::START);
            let source = &mut source;
            one_file(page, &listing, format, source, KEY, choice, view, series).map(drop)
        })
    }

    fn series(n: usize) -> Vec<Revision> {
        (1..=n)
            .map(|i| Revision {
                id: Id::Sha1([0; 20]),
                body: format!("tree 0\n\nSubject {i}\n\nbody").into_bytes(),
            })
            .collect()
    }

    fn row(step: usize, file: usize, name: &str, stat: &str) -> String {
        let link = in_diff(step, file);
        format!(
            r#"<li id="f{file}"><a href="{link}"><span><bdi>{name}</bdi></span> <span class="stat">{stat}</span></a></li>"#
        )
    }

    fn lines_of(added: u32, removed: u32) -> String {
        format!(r#"<b class="add">+{added}</b> <b class="del">−{removed}</b>"#)
    }

    /// Not even one that turns out to hold no lines to compare.
    #[test]
    fn no_file_is_read_once_the_page_has_spent_its_steps() {
        let mut raw = Vec::new();
        record(&mut raw, 'A', "100644", &blob(1), "a");
        let admission = Alloc::UNLIMITED;
        let reads = |steps: usize| {
            let source = Fake {
                reads: 0,
                limit: None,
            };
            let mut counter = Counter::new(Format::Sha1, source, later());
            let spend = |left: &mut usize| {
                *left -= steps;
                Ok(())
            };
            counter.budget.compare(spend).unwrap();
            let mut input = raw.as_slice();
            let mut listing = Listing::read(&admission, Format::Sha1, &mut input)
                .ok()
                .unwrap();
            listing.measure(&admission, &mut counter).ok().unwrap();
            counter.source.reads
        };
        assert_eq!(reads(stat::PAGE_STEPS - 1), 1);
        assert_eq!(reads(stat::PAGE_STEPS), 0);
    }

    #[test]
    fn the_list_escapes_untrusted_paths_without_script() {
        let mut raw = Vec::new();
        record(&mut raw, 'D', "120000", &blob(1), "<old>&\"");
        record(&mut raw, 'A', "120000", &blob(1), "<b>/new\u{202e}<script>");
        let (html, reads) = listed(&raw, None, 3, 0);
        assert_eq!(reads, 0);
        assert!(!html.contains("<script") && !html.contains("<old>") && !html.contains("<b>/"));
        // An exact rename counts as unchanged lines.
        let want = format!(
            "<h2 id=\"files\">Files</h2><ul class=\"files\"><li class=\"folder\"><bdi>&lt;b&gt;/</bdi></li>\
             <li id=\"f2\"><a href=\"{}\"><span><bdi>new<em>U+202E</em>&lt;script&gt;</bdi> \
             <small>from <bdi>&lt;old&gt;&amp;&quot;</bdi></small> <small>Renamed · symlink</small></span> \
             <span class=\"stat\">renamed {}</span></a></li></ul>",
            in_diff(3, 2),
            lines_of(0, 0)
        );
        assert!(html.starts_with(&want), "{html}");
    }

    #[test]
    fn a_folder_is_named_once_above_its_files() {
        let mut raw = Vec::new();
        for path in ["LICENSE", "a/b.rs", "a/b/c.rs", "a/b/d.rs", "a/e.rs", "top"] {
            let ids = (&*blob(1), &*blob(1));
            line(&mut raw, ("100644", "100644"), ids, 'M', path);
        }
        let (html, _) = listed(&raw, None, 0, 0);
        let folder = |name: &str| format!("<li class=\"folder\">{name}</li>");
        let none = lines_of(0, 0);
        let want = [
            "<ul class=\"files\">".to_owned(),
            row(0, 1, "LICENSE", &none),
            folder("<bdi>a/</bdi>"),
            row(0, 2, "b.rs", &none),
            folder("<bdi>a/b/</bdi>"),
            row(0, 3, "c.rs", &none),
            row(0, 4, "d.rs", &none),
            folder("<bdi>a/</bdi>"),
            row(0, 5, "e.rs", &none),
            folder("Top folder"),
            row(0, 6, "top", &none),
            "</ul>".to_owned(),
        ];
        assert!(html.contains(&want.concat()), "{html}");
    }

    #[test]
    fn counting_reads_only_what_it_must() {
        let mut raw = Vec::new();
        let (one, two, nine) = (&*blob(1), &*blob(2), &*blob(9));
        line(&mut raw, ("100644", "100755"), (one, one), 'M', "mode");
        line(&mut raw, ("000000", "160000"), (ZERO, nine), 'A', "module");
        line(&mut raw, ("100644", "160000"), (two, nine), 'T', "swap");
        line(&mut raw, ("100644", "100644"), (two, &blob(3)), 'M', "text");
        let (html, reads) = listed(&raw, None, 0, 0);
        assert_eq!(reads, 3);
        for value in [
            format!("<small>Modified · regular file → executable</small></span> <span class=\"stat\">{}</span>", lines_of(0, 0)),
            "<small>Added · submodule</small></span> <span class=\"stat\">added submodule</span>".to_owned(),
            format!("<span class=\"stat\">type changed {}</span>", lines_of(0, 2)),
            row(0, 4, "text", &lines_of(3, 2)),
            "4 files changed, 3 insertions(+), 4 deletions(−)</p>".to_owned(),
        ] {
            assert!(html.contains(&value), "{value}\n{html}");
        }
        // A submodule's IDs are the change, beside the lines of a file that
        // it took the place of.
        let page = |file| shown(&raw, FileChoice { step: 0, file }, &[]);
        let module = format!("<p>Submodule <code>none</code> → <code>{nine}</code></p>");
        assert!(page(2).contains(&format!("2 of 4 · Added · submodule</p>{module}<nav")));
        let swap = page(3);
        assert!(swap.contains(&module), "{swap}");
        assert_eq!(swap.matches("</i>-2-").count(), 2);
        assert!(page(1).contains("regular file → executable</p><p>No content change.</p>"));
    }

    /// Also where the forge has the other side no more.
    #[test]
    fn a_submodule_that_took_the_place_of_a_file_is_always_named() {
        let id = blob(9);
        let file = Side {
            mode: "100644",
            id: "gone",
        };
        let module = Side {
            mode: "160000",
            id: &id,
        };
        let place = files::Place {
            file: in_diff(0, 1),
            at: 1,
            of: 1,
            before: None,
            after: None,
        };
        for (old, new, ids) in [(file, module, ["none", &id]), (module, file, [&id, "none"])] {
            let html = rendered(|page| {
                let change = Change::between(b"swap", old, new);
                let shown = change.show(page, &place, lines::View::START, || Ok(None))?;
                assert!(!shown);
                Ok(())
            });
            let [from, to] = ids;
            let want = format!(
                "</p><p>Submodule <code>{from}</code> → <code>{to}</code></p><p>Not compared: "
            );
            assert!(html.contains(&want), "{html}");
        }
    }

    #[test]
    fn reader_limits_close_the_comparison_budget() {
        let mut raw = Vec::new();
        let text = ("100644", "100644");
        let (one, four) = (&*blob(1), &*blob(4));
        line(&mut raw, text, (four, &blob(5)), 'M', "big");
        line(&mut raw, text, (four, &blob(6)), 'M', "again");
        line(&mut raw, text, (&blob(2), &blob(3)), 'M', "text");
        line(&mut raw, ("100644", "100755"), (one, one), 'M', "mode");
        let (html, reads) = listed(&raw, Some(4), 0, 0);
        assert_eq!(reads, 1);
        for value in [
            row(0, 1, "big", "not read"),
            row(0, 2, "again", "not counted"),
            row(0, 3, "text", "not counted"),
            "4 files changed, 0 insertions(+), 0 deletions(−) · lines not counted for 3 files</p>"
                .to_owned(),
        ] {
            assert!(html.contains(&value), "{value}\n{html}");
        }
        assert!(html.contains(&lines_of(0, 0)));
    }

    #[test]
    fn a_list_past_its_share_of_the_page_leads_on_to_the_rest() {
        let mut raw = Vec::new();
        for path in ["a", "b", "c"] {
            let ids = (&*blob(1), &*blob(1));
            line(&mut raw, ("100644", "100755"), ids, 'M', path);
        }
        let head = "<h2 id=\"files\">Files</h2>".len();
        for (filled, rows, words) in [
            (files::LIST - head, 0, "3 more files"),
            (files::LIST - head - 1, 1, "2 more files"),
        ] {
            let (html, _) = listed(&raw, None, 2, filled);
            assert_eq!(html.matches("<li id=").count(), rows, "{html}");
            let on = format!(
                "<p class=\"cut\">{words} would make this page too long. <a href=\"{}\">Go on with the first of them</a>",
                in_diff(2, rows + 1)
            );
            assert!(html.contains(&on), "{html}");
            // The totals count every file.
            assert!(html.contains("3 files changed, 0 insertions(+)"));
        }
    }

    #[test]
    fn each_file_leads_to_its_neighbours_and_back_to_its_row() {
        let mut raw = Vec::new();
        let text = ("100644", "100644");
        line(&mut raw, text, (&blob(2), &blob(3)), 'M', "a");
        record(&mut raw, 'D', "100644", &blob(1), "b");
        line(&mut raw, text, (&blob(2), &blob(3)), 'M', "c");
        record(&mut raw, 'A', "100644", &blob(1), "d");
        line(&mut raw, text, (&blob(2), &blob(3)), 'M', "e");
        let (series, key) = (series(3), "0".repeat(64));
        let bar = |step: usize, before: Option<usize>, row: usize, at: usize, after| {
            let link = |rel: &str, to: Option<usize>, words: &str| {
                to.map_or("<span></span>".to_owned(), |to| {
                    format!(
                        "<a rel=\"{rel}\" href=\"{}\">{words} file</a>",
                        in_diff(step, to)
                    )
                })
            };
            let list = match step {
                0 => format!("?pr={key}#f{row}"),
                _ => format!("?pr={key}&amp;commit={step}#f{row}"),
            };
            format!(
                "<nav class=\"bar\" aria-label=\"Files\">{}<a href=\"{list}\">All files <small>{at} of 4</small></a>{}</nav>",
                link("prev", before, "Previous"),
                link("next", after, "Next")
            )
        };
        // The list has no row for the half that a rename deleted, so no
        // link leads there, and its own page is at the rename's place.
        for (file, before, row, at, after) in [
            (1, None, 1, 1, Some(3)),
            (3, Some(1), 3, 2, Some(4)),
            (4, Some(3), 4, 3, Some(5)),
            (2, Some(3), 4, 3, Some(5)),
            (5, Some(4), 5, 4, None),
        ] {
            for step in [0, 2, 3] {
                let html = shown(&raw, FileChoice { step, file }, &series);
                let bar = bar(step, before, row, at, after);
                assert!(html.ends_with(&bar), "{bar}\n{html}");
                assert!(html.contains(&format!("<p class=\"about\">{at} of 4 · ")));
                let commit = format!(
                    "<p class=\"about\"><a href=\"?pr={key}&amp;commit={step}\">Commit {step}: <bdi>Subject {step}</bdi></a></p>"
                );
                assert_eq!(html.starts_with(&commit), step > 0, "{html}");
                // Only the last one leads on, and not in the next file's place.
                let next = format!("<a href=\"?pr={key}&amp;commit=3\">Next commit</a></nav>");
                let decide = format!("<a href=\"?pr={key}#decision\">Decision</a></nav>");
                let last = after.is_none();
                assert_eq!(html.contains(&next), last && step == 2, "{html}");
                assert_eq!(html.contains(&decide), last && step != 2, "{html}");
            }
        }
    }
}
