//! Only replay output selects paths and object IDs.
use super::*;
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

struct Side<'a> {
    mode: &'a str,
    id: &'a str,
}
impl Side<'_> {
    fn read<A: Reservations>(
        &self,
        format: Format,
        first: &mut Reader<'_, A>,
        second: &mut Reader<'_, A>,
    ) -> Result<Vec<u8>, Failure> {
        match self.mode {
            "000000" | "160000" => Ok(Vec::new()),
            "100644" | "100755" | "120000" => {
                let id = Id::from_hex(format, self.id).ok_or_else(invalid)?;
                match first.read_blob(id) {
                    Err(Error::Missing) => Ok(second.read_blob(id)?),
                    other => Ok(other?),
                }
            }
            _ => Err(invalid().into()),
        }
    }
}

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

    fn link(
        &self,
        page: &mut Page<'_, impl Reservations>,
        key: Id,
        step: usize,
        file: usize,
    ) -> Render {
        page.markup(format_args!(
            "<article id=\"change{step}-{file}\"><div><a href=\"?ticket={key}&amp;step={step}&amp;file={file}\"><bdi>"
        ))?;
        page.review_text(self.path, false)?;
        page.text("</bdi></a></div><small>")?;
        self.describe(page)?;
        page.text("</small></article>")
    }

    fn describe(&self, page: &mut Page<'_, impl Reservations>) -> Render {
        page.text(self.status)?;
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
        self.describe(page)?;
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

fn choose<'a>(raw: &mut &'a [u8], choice: FileChoice) -> Result<Change<'a>, Failure> {
    for n in 1..=choice.file {
        if !raw.starts_with(b":") {
            break;
        }
        let change = Change::parse(field(raw)?, field(raw)?)?;
        if n == choice.file {
            return Ok(change);
        }
    }
    Err(Failure::Usage)
}

fn changes(
    page: &mut Page<'_, impl Reservations>,
    raw: &mut &[u8],
    key: Id,
    step: usize,
) -> Result<(), Failure> {
    let mut n = 0;
    while raw.starts_with(b":") {
        let change = Change::parse(field(raw)?, field(raw)?)?;
        n += 1;
        change.link(page, key, step, n)?;
    }
    if n == 0 {
        page.text("<p>No file changes.</p>")?;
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

fn summary(
    page: &mut Page<'_, impl Reservations>,
    mut raw: &[u8],
    series: &[td_git::pack::Revision],
) -> Result<(), Failure> {
    let (mut added, mut modified, mut deleted, mut types) = (0usize, 0usize, 0usize, 0usize);
    let (mut links, mut modules, mut executable) = (0usize, 0usize, 0usize);
    while raw.starts_with(b":") {
        let change = Change::parse(field(&mut raw)?, field(&mut raw)?)?;
        match change.status {
            "Added" => added += 1,
            "Modified" => modified += 1,
            "Deleted" => deleted += 1,
            "Type changed" => types += 1,
            _ => return Err(invalid().into()),
        }
        let modes = [change.old.mode, change.new.mode];
        links += usize::from(modes.contains(&"120000"));
        modules += usize::from(modes.contains(&"160000"));
        executable += usize::from(change.old.mode != "100755" && change.new.mode == "100755");
    }
    let files = added + modified + deleted + types;
    let commits = series.len();
    let plural = |n| if n == 1 { "" } else { "s" };
    page.markup(format_args!(
        r#"<section class="overview" aria-label="Change summary"><strong>{commits} commit{} · {files} file{} against main</strong>
        <br>{added} added · {modified} modified · {deleted} deleted · {types} type change{}"#,
        plural(commits), plural(files), plural(types)
    ))?;
    if links + modules + executable > 0 {
        page.markup(format_args!(
            r#"<p>{links} symlink{} · {modules} submodule{} · {executable} newly executable</p>"#,
            plural(links),
            plural(modules)
        ))?;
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
        let change = choose(&mut input, choice)?;
        if change.old.id == change.new.id || change.path.len() > path.len() {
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
            let change = choose(&mut input, choice)?;
            let next = input.starts_with(b":");
            file_links(page, key, choice, next)?;
            if let Some((source, commit)) = commit {
                heading(page, choice.step, source, commit, true)?;
            } else {
                page.text("<h2>Combined diff against main</h2>")?;
            }
            if change.preview(page, ticket.format, topic, onto)? {
                if let Some(count) = drafts {
                    feedback::form(page, key, choice, count)?;
                }
            }
            file_links(page, key, choice, next)?;
            return Ok(());
        }
        summary(page, input, &series)?;
        let tree = Commit::parse(ticket.format, &last.body)
            .ok_or_else(invalid)?
            .tree;
        page.text("<h2 id=\"files\">All file changes</h2>")?;
        changes(page, &mut input, key, 0)?;
        page.markup(format_args!(
            "<h2 id=\"series\">Commit series ({})</h2>",
            series.len()
        ))?;
        for (i, commit) in series.iter().enumerate() {
            let source = original(ticket.format, &mut input)?;
            heading(page, i + 1, source, commit, false)?;
            changes(page, &mut input, key, i + 1)?;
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
        let html = rendered(|page| summary(page, b"", &series));
        let (_, list) = html.split_once("<ol>").unwrap();
        let (list, rest) = list.split_once("</ol>").unwrap();
        assert_eq!(list.matches("<li>").count(), 200);
        assert_eq!(list.matches("…</bdi>").count(), 200);
        assert!(list.len() <= 60 << 10, "{}", list.len());
        assert!(rest.starts_with(r##"<a href="#commit201">1 more in series</a>"##));
    }
}
