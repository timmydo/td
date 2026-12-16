//! Only replay output selects paths and object IDs.
use super::*;
use td_git::object::{Commit, Committer};

#[derive(Clone, Copy)]
pub(super) struct FileChoice {
    step: usize,
    file: usize,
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
            "<article><div><a href=\"?ticket={key}&amp;step={step}&amp;file={file}\"><bdi>"
        ))?;
        page.review_text(self.path, false)?;
        page.markup(format_args!(
            "</bdi></a></div><small>{} &middot; {} → {}</small></article>",
            self.status, self.old.mode, self.new.mode
        ))
    }

    fn preview<A: Reservations>(
        &self,
        page: &mut Page<'_, A>,
        format: Format,
        topic: &mut Reader<'_, A>,
        onto: &mut Reader<'_, A>,
    ) -> Result<(), Failure> {
        page.text("<h2><bdi>")?;
        page.review_text(self.path, false)?;
        page.markup(format_args!("</bdi></h2><p>{}</p><dl><dt>Before &middot; {}</dt><dd><code>{}</code></dd><dt>After &middot; {}</dt><dd><code>{}</code></dd></dl>",self.status,self.old.mode,self.old.id,self.new.mode,self.new.id))?;
        if self.old.mode == "160000" || self.new.mode == "160000" {
            page.text("<p>Submodule references are shown by ID only.</p>")?;
            if [self.old.mode, self.new.mode]
                .into_iter()
                .all(|m| matches!(m, "000000" | "160000"))
            {
                return Ok(());
            }
        } else if self.old.id == self.new.id {
            page.text("<p>No content change.</p>")?;
            return Ok(());
        }
        let old = self.old.read(format, onto, topic)?;
        let new = self.new.read(format, topic, onto)?;
        lines::show(page, &old, &new)?;
        Ok(())
    }
}

fn field<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], Failure> {
    let n = input.iter().position(|c| *c == 0).ok_or_else(invalid)?;
    let item = input.get(..n).ok_or_else(invalid)?;
    *input = input.get(n + 1..).ok_or_else(invalid)?;
    Ok(item)
}

fn changes<'a>(
    page: &mut Page<'_, impl Reservations>,
    raw: &mut &'a [u8],
    key: Id,
    step: usize,
    choice: Option<FileChoice>,
) -> Result<Option<Change<'a>>, Failure> {
    let mut n = 0;
    while raw.starts_with(b":") {
        let header = field(raw)?;
        let change = Change::parse(header, field(raw)?)?;
        n += 1;
        if let Some(choice) = choice {
            if choice.step == step && choice.file == n {
                return Ok(Some(change));
            }
        } else {
            change.link(page, key, step, n)?;
        }
    }
    if n == 0 && choice.is_none() {
        page.text("<p>No file changes.</p>")?;
    }
    Ok(None)
}

pub(super) fn render<A: Reservations>(
    page: &mut Page<'_, A>,
    ticket: &Ticket,
    selected: Selected,
    key: Id,
    choice: Option<FileChoice>,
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
            let change =
                changes(page, &mut input, key, choice.step, Some(choice))?.ok_or(Failure::Usage)?;
            page.markup(format_args!(
                "<p><a href=\"?ticket={key}\">Back to review</a></p>"
            ))?;
            if let Some((source, commit)) = commit {
                heading(page, choice.step, source, commit, true)?;
            } else {
                page.text("<h2>Combined diff against main</h2>")?;
            }
            return change.preview(page, ticket.format, topic, onto);
        }
        let tree = Commit::parse(ticket.format, &last.body)
            .ok_or_else(invalid)?
            .tree;
        page.text("<h2>Proposed landing</h2><dl>")?;
        page.markup(format_args!(
            "<dt>Source base</dt><dd><code>{base}</code></dd>"
        ))?;
        page.markup(format_args!(
            "<dt>Result tree</dt><dd><code>{tree}</code></dd></dl>"
        ))?;
        page.text("<h2>All file changes</h2>")?;
        changes(page, &mut input, key, 0, None)?;
        page.markup(format_args!("<h2>Commit series ({})</h2>", series.len()))?;
        for (i, commit) in series.iter().enumerate() {
            let source = original(ticket.format, &mut input)?;
            heading(page, i + 1, source, commit, false)?;
            changes(page, &mut input, key, i + 1, None)?;
        }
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
    page.markup(format_args!("<{tag}>Commit {step}</{tag}><dl>"))?;
    page.markup(format_args!(
        "<dt>Submitted</dt><dd><code>{source}</code></dd>"
    ))?;
    page.markup(format_args!(
        "<dt>Proposed</dt><dd><code>{}</code></dd></dl>",
        commit.id
    ))?;
    page.text("<pre class=\"commit\">")?;
    page.review_text(&commit.body, true)?;
    page.text("</pre>")
}

pub(super) const MAX_INPUT: usize = 256 << 10;

// A visible CR takes 15 bytes. Other expansions need at most 15
// bytes per two input bytes, leaving at least 128 KiB for markup.
pub(super) fn fits_review(bytes: &[u8], limit: usize) -> bool {
    bytes.len() <= limit && bytes.iter().filter(|&&b| b == b'\r').count() <= limit - bytes.len()
}

fn message(body: &[u8]) -> Result<&str, Error> {
    let split = body
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .ok_or(Error::Limit)?;
    body.get(split + 2..)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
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
mod tests {
    use super::*;

    #[test]
    fn validate_only_disclosed_message_bytes() {
        assert_eq!(message(b"author \xff\n\nok\n\nbody"), Ok("ok\n\nbody"));
        assert_eq!(message(b"header\n\nbad\xff"), Err(Error::Limit));
        assert_eq!(message(b"header\n\nbad\0"), Err(Error::Limit));
    }
}
