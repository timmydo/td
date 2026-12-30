//! The pages of the issue list and their forms (DESIGN.md, "Issues"). An
//! answer to a form is at another path than the pages, so links name `/`.
use super::*;
use crate::repository::issues::{self as store, Draft, Refused};
use std::fmt;

const PER_PAGE: u64 = 50;
/// What the search box holds, in bytes. Percent-encoded in a link, this
/// stays within one piece of markup.
const MAX_FIND: usize = 240;

/// Indexed by the stored rank.
const HEADINGS: &[&str] = &["Now", "Next", "Later", "Not sorted"];

fn heading(rank: u64) -> Result<&'static str, Failure> {
    let index = usize::try_from(rank).map_err(|_| invalid())?;
    Ok(HEADINGS.get(index).copied().ok_or_else(invalid)?)
}

fn utc(row: &Row<'_>, i: usize) -> Result<overrides::Utc, Failure> {
    match row.get(i) {
        Some(Value::Time(at)) => Ok(overrides::Utc(u64::try_from(at).map_err(|_| invalid())?)),
        _ => Err(invalid().into()),
    }
}

/// One list, as its query names it.
struct View<'a> {
    closed: bool,
    area: Option<&'a str>,
    find: Option<&'a str>,
    page: u64,
}

impl<'a> View<'a> {
    fn parse(query: &'a str, scratch: &'a mut [u8; MAX_FIND]) -> Result<Self, Failure> {
        let mut fields = query.split('&');
        let closed = match fields.next() {
            Some("open") => false,
            Some("closed") => true,
            _ => return Err(Failure::Usage),
        };
        let (mut area, mut find, mut page) = (None, None, None);
        for field in fields {
            let (name, value) = field.split_once('=').ok_or(Failure::Usage)?;
            let slot = match name {
                "area" if !closed => &mut area,
                "find" => &mut find,
                "page" => &mut page,
                _ => return Err(Failure::Usage),
            };
            if slot.is_some() {
                return Err(Failure::Usage);
            }
            *slot = Some(value);
        }
        let find = match find {
            Some(raw) => Some(feedback::decode(raw, scratch)?.trim()),
            None => None,
        };
        Ok(Self {
            closed,
            area: match area.filter(|name| !name.is_empty()) {
                Some(name) => Some(store::area(name).map_err(|_| Failure::Usage)?),
                None => None,
            },
            find: find.filter(|text| !text.is_empty()),
            page: page.map_or(Ok(1), store::whole)?,
        })
    }

    fn name(&self) -> &'static str {
        if self.closed {
            "closed"
        } else {
            "open"
        }
    }

    fn holds(&self, area: &str, texts: [&str; 2]) -> bool {
        self.area.is_none_or(|name| name == area)
            && self
                .find
                .is_none_or(|find| texts.iter().any(|text| finds(text, find)))
    }
}

/// Whether `text` holds `find`, which is not empty, but for the case of
/// ASCII letters.
fn finds(text: &str, find: &str) -> bool {
    text.as_bytes()
        .windows(find.len().max(1))
        .any(|part| part.eq_ignore_ascii_case(find.as_bytes()))
}

/// Another page of a list, for an attribute.
struct Link<'a>(&'a View<'a>, u64);

impl fmt::Display for Link<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(view, page) = self;
        write!(f, "/?issues={}", view.name())?;
        if let Some(area) = view.area {
            write!(f, "&amp;area={area}")?;
        }
        if let Some(find) = view.find {
            f.write_str("&amp;find=")?;
            for b in find.bytes() {
                if b.is_ascii_alphanumeric() {
                    write!(f, "{}", char::from(b))?;
                } else {
                    write!(f, "%{b:02X}")?;
                }
            }
        }
        write!(f, "&amp;page={page}")
    }
}

/// The areas an issue may have, one a line.
struct Areas(Vec<u8>);

impl Areas {
    fn read(admission: &impl Reservations, db: &mut Db<'_>) -> Result<Self, Failure> {
        let mut names = Vec::new();
        store::each_area(db, |name| {
            for part in [name, "\n"] {
                td_alloc::extend_from_slice_in(admission, &mut names, part.as_bytes())
                    .map_err(Error::from)?;
            }
            Ok(())
        })?;
        Ok(Self(names))
    }

    /// `kept` is offered too if the list lacks it, and chosen, or `other`, for
    /// a `selected` that is not offered.
    fn options(
        &self,
        page: &mut Page<'_, impl Reservations>,
        selected: &str,
        kept: Option<&str>,
    ) -> Result<(), Failure> {
        let names = std::str::from_utf8(&self.0).map_err(|_| invalid())?;
        let has = |area: &str| names.lines().any(|name| name == area);
        let gone = kept.filter(|kept| !has(kept));
        // Else a browser would choose the first.
        let selected = if selected.is_empty() || has(selected) || gone == Some(selected) {
            selected
        } else {
            kept.unwrap_or("other")
        };
        for name in names.lines().chain(gone) {
            let chosen = if name == selected { " selected" } else { "" };
            page.markup(format_args!("<option{chosen}>{name}</option>"))?;
        }
        Ok(())
    }
}

struct Entry<'a> {
    number: u64,
    area: &'a str,
    title: &'a str,
    /// The branch it is worked on in, or empty.
    claim: &'a str,
}

/// The rows of one page of a list, out of all it holds.
struct Rows<'a, 'p, A> {
    page: &'a mut Page<'p, A>,
    view: &'a View<'a>,
    seen: u64,
    rank: Option<u64>,
}

impl<A: Reservations> Rows<'_, '_, A> {
    /// The entry's place is taken whether or not this page shows it.
    fn shows(&mut self) -> bool {
        let at = self.seen;
        self.seen += 1;
        at / PER_PAGE + 1 == self.view.page
    }

    fn entry(&mut self, entry: &Entry<'_>) -> Render {
        let page = &mut *self.page;
        page.markup(format_args!(
            r#"<article><div><a href="/?issue={}">"#,
            entry.number
        ))?;
        page.plain_text(entry.title.as_bytes(), true)?;
        page.markup(format_args!("</a><br><small>#{} &middot; ", entry.number))
    }

    fn open(&mut self, rank: u64, entry: &Entry<'_>) -> Result<(), Failure> {
        if !self.shows() {
            return Ok(());
        }
        if self.rank != Some(rank) {
            self.rank = Some(rank);
            self.page
                .markup(format_args!("<h2>{}</h2>", heading(rank)?))?;
        }
        self.entry(entry)?;
        let area = entry.area;
        self.page.markup(format_args!(
            r#"<a href="/?issues=open&amp;area={area}">{area}</a>"#
        ))?;
        if !entry.claim.is_empty() {
            self.page.text(" &middot; claimed by ")?;
            branch(self.page, entry.claim)?;
        }
        Ok(self.page.text("</small></div></article>")?)
    }

    fn closed(&mut self, at: overrides::Utc, entry: &Entry<'_>) -> Result<(), Failure> {
        if !self.shows() {
            return Ok(());
        }
        self.entry(entry)?;
        Ok(self.page.markup(format_args!(
            "{} &middot; closed {at}</small></div></article>",
            entry.area
        ))?)
    }

    /// Whether what is read already says there is a further page.
    fn full(&self) -> bool {
        self.seen > self.view.page.saturating_mul(PER_PAGE)
    }
}

fn entry<'r>(row: &'r Row<'_>, claim: Option<usize>) -> Result<Entry<'r>, Failure> {
    Ok(Entry {
        number: number(row, 0)?,
        area: text(row, 2)?,
        title: text(row, 3)?,
        claim: claim.map_or(Ok(""), |i| text(row, i))?,
    })
}

fn read_open<A: Reservations>(db: &mut Db<'_>, rows: &mut Rows<'_, '_, A>) -> Result<(), Failure> {
    let view = rows.view;
    let stale = store::stale(db)?;
    if view.find.is_some() {
        return db.query("issue_texts", &[stale], |r| {
            let entry = entry(&r, Some(4))?;
            if view.holds(entry.area, [entry.title, text(&r, 5)?]) {
                rows.open(number(&r, 1)?, &entry)?;
            }
            Ok(())
        });
    }
    let args = [Arg::Value(Text(view.area.unwrap_or_default())), stale];
    let (query, args) = match view.area {
        Some(_) => ("issues_in", args.as_slice()),
        None => ("issues", args.get(1..).ok_or_else(invalid)?),
    };
    db.query(query, args, |r| {
        rows.open(number(&r, 1)?, &entry(&r, Some(4))?)
    })
}

fn read_closed<A: Reservations>(
    db: &mut Db<'_>,
    rows: &mut Rows<'_, '_, A>,
) -> Result<(), Failure> {
    let view = rows.view;
    if view.find.is_some() {
        return db.query("issue_texts_closed", &[], |r| {
            let entry = entry(&r, None)?;
            if view.holds(entry.area, [entry.title, text(&r, 4)?]) {
                rows.closed(utc(&r, 1)?, &entry)?;
            }
            Ok(())
        });
    }
    let mut from = Some((i64::MAX, 0));
    while let Some((before, after)) = from.take().filter(|_| !rows.full()) {
        let args = [Arg::Value(Value::Time(before)), Arg::Value(Uint(after))];
        db.query("issues_closed", &args, |r| {
            let entry = entry(&r, None)?;
            if let Some(Value::Time(at)) = r.get(1) {
                from = Some((at, entry.number));
            }
            rows.closed(utc(&r, 1)?, &entry)
        })?;
    }
    Ok(())
}

pub(super) fn list(page: &mut Page<'_, impl Reservations>, query: &str) -> Result<(), Failure> {
    let mut scratch = [0; MAX_FIND];
    let view = View::parse(query, &mut scratch)?;
    let (title, other, label) = if view.closed {
        ("Closed issues", "open", "Open")
    } else {
        ("Issues", "closed", "Closed")
    };
    page.markup(format_args!(
        r#"<div class="row"><h1>{title}</h1><nav class="tools"><a href="/?issues={other}">{label}</a><a href="/?issues=new"#
    ))?;
    if let Some(area) = view.area {
        page.markup(format_args!("&amp;area={area}"))?;
    }
    page.markup(format_args!(
        r#"">New issue</a></nav></div><form method="get" action="/" class="find"><input type="hidden" name="issues" value="{}">"#,
        view.name()
    ))?;
    connect(|db| {
        db.snapshot(|db| {
            if !view.closed {
                page.text(r#"<label>Area<select name="area"><option value="">All</option>"#)?;
                let areas = Areas::read(page.admission, db)?;
                areas.options(page, view.area.unwrap_or_default(), view.area)?;
                page.text("</select></label>")?;
            }
            page.text(r#"<label>Text<input name="find" maxlength="80" value=""#)?;
            page.escape(view.find.unwrap_or_default().as_bytes(), true)?;
            page.text(r#""></label><button>Show</button></form>"#)?;
            let mut rows = Rows {
                page,
                view: &view,
                seen: 0,
                rank: None,
            };
            if view.closed {
                read_closed(db, &mut rows)?;
            } else {
                read_open(db, &mut rows)?;
            }
            let (seen, more) = (rows.seen, rows.full());
            if seen <= (view.page - 1).saturating_mul(PER_PAGE) {
                page.text("<p>No issues here.</p>")?;
            }
            page.text(r#"<nav class="tools">"#)?;
            if view.page > 1 {
                page.markup(format_args!(
                    r#"<a href="{}">Previous page</a>"#,
                    Link(&view, view.page - 1)
                ))?;
            }
            if more {
                page.markup(format_args!(
                    r#"<a href="{}">Next page</a>"#,
                    Link(&view, view.page + 1)
                ))?;
            }
            Ok(page.text("</nav>")?)
        })
    })
}

/// A refused form, shown again with what was typed.
struct Again<'a> {
    refused: Refused,
    typed: Typed<'a>,
}

#[derive(Clone, Copy)]
enum Typed<'a> {
    Nothing,
    Text {
        area: &'a str,
        title: &'a str,
        text: &'a str,
    },
    Reason(&'a str),
}

fn notice(page: &mut Page<'_, impl Reservations>, again: Option<&Again<'_>>) -> Render {
    let Some(again) = again else { return Ok(()) };
    page.markup(format_args!(
        r#"<p class="cut">Not saved: {}.</p>"#,
        again.refused
    ))
}

/// The fields filing and editing share.
fn fields(
    page: &mut Page<'_, impl Reservations>,
    areas: &Areas,
    (area, kept): (&str, Option<&str>),
    title: &str,
    description: &str,
) -> Result<(), Failure> {
    page.text(r#"<label>Area<select name="area">"#)?;
    areas.options(page, area, kept)?;
    page.markup(format_args!(
        r#"</select></label><label>Title<input name="title" required maxlength="{}" value=""#,
        store::MAX_TITLE
    ))?;
    page.escape(title.as_bytes(), true)?;
    // The first line end after the tag is not part of the text.
    page.markup(format_args!(
        "\"></label><label>Description<textarea name=\"text\" rows=\"12\" maxlength=\"{}\">\n",
        store::MAX_DESCRIPTION
    ))?;
    page.escape(description.as_bytes(), true)?;
    Ok(page.text("</textarea></label>")?)
}

/// The form that files an issue. `query` is what follows `issues=new`.
pub(super) fn new(page: &mut Page<'_, impl Reservations>, query: &str) -> Result<(), Failure> {
    let area = match query.strip_prefix("&area=") {
        Some(name) => store::area(name).map_err(|_| Failure::Usage)?,
        None if query.is_empty() => "other",
        None => return Err(Failure::Usage),
    };
    file(page, area, "", "", None)
}

fn file(
    page: &mut Page<'_, impl Reservations>,
    area: &str,
    title: &str,
    text: &str,
    again: Option<&Again<'_>>,
) -> Result<(), Failure> {
    let areas = connect(|db| Areas::read(page.admission, db))?;
    page.text(r#"<div class="row"><h1>New issue</h1><nav class="tools"><a href="/?issues=open">Issues</a></nav></div>"#)?;
    notice(page, again)?;
    page.text("<p>Something left to do. A decision or a reason belongs in a commit.</p>")?;
    filing(page, &areas, (area, None), title, text)
}

fn filing(
    page: &mut Page<'_, impl Reservations>,
    areas: &Areas,
    area: (&str, Option<&str>),
    title: &str,
    text: &str,
) -> Result<(), Failure> {
    page.text(r#"<form method="post" action="/issue" class="comment"><input type="hidden" name="new" value="issue">"#)?;
    fields(page, areas, area, title, text)?;
    Ok(page.text("<button>File issue</button></form>")?)
}

/// One issue and the forms that change it.
pub(super) fn show(page: &mut Page<'_, impl Reservations>, query: &str) -> Result<(), Failure> {
    match one(page, store::whole(query)?, None) {
        Err(Failure::Issue(Refused::Missing)) => Err(Failure::MissingCandidate),
        result => result,
    }
}

fn one(
    page: &mut Page<'_, impl Reservations>,
    id: u64,
    again: Option<&Again<'_>>,
) -> Result<(), Failure> {
    let mut found = false;
    connect(|db| {
        db.snapshot(|db| {
        let areas = Areas::read(page.admission, db)?;
        let mut prs = Page {
            admission: page.admission,
            body: Vec::new(),
        };
        let epoch = db.ready.store_epoch;
        let naming = [Arg::Value(Uint(id)), Arg::Value(Bytes(&epoch))];
        let mut named = Vec::new();
        db.query("naming_issue", &naming, |r| {
            let pr = (stack::named(text(&r, 0)?)?, bytes::<32>(&r, 1)?, store::flag(&r, 2)?);
            td_alloc::push_in(page.admission, &mut named, pr).map_err(|_| refs::Error::Allocation.into())
        })?;
        for (name, ticket, on_top) in &named {
            if *on_top {
                let lease = stack::lease(db, ticket)?;
                if !lease.current && !stack::stands(db, &lease)? {
                    continue;
                }
            }
            let ticket = Id::Sha256(*ticket);
            prs.markup(format_args!(
                r#"<p>Closed when this lands: <a href="/?pr={ticket}">"#
            ))?;
            branch(&mut prs, name.as_str())?;
            prs.text("</a></p>")?;
        }
        let args = [Arg::Value(Uint(id)), store::stale(db)?];
        db.query("issue", &args, |r| {
            found = true;
            let (version, open, rank) = (number(&r, 0)?, store::flag(&r, 1)?, number(&r, 2)?);
            let (area, title, description) = (text(&r, 3)?, text(&r, 4)?, text(&r, 5)?);
            page.markup(format_args!(r#"<div class="row"><h1>#{id} "#))?;
            page.plain_text(title.as_bytes(), true)?;
            page.text(r#"</h1><nav class="tools"><a href="/?issues=open">Issues</a><a href="/?issues=new">New issue</a></nav></div>"#)?;
            notice(page, again)?;
            let state = if open { heading(rank)? } else { "Closed" };
            page.markup(format_args!(
                r#"<p><span class="badge">{state}</span> <a href="/?issues=open&amp;area={area}">{area}</a></p>"#
            ))?;
            match (text(&r, 6)?, text(&r, 7)?) {
                ("", "") => {}
                (reason, "") => {
                    page.text("<p>Closed: ")?;
                    page.plain_text(reason.as_bytes(), true)?;
                    page.text("</p>")?;
                }
                (_, commit) => page.markup(format_args!("<p>Landed in <code>{commit}</code></p>"))?,
            }
            let claim = text(&r, 12)?;
            if !claim.is_empty() {
                page.text(r#"<form method="post" action="/issue"><p>Claimed by "#)?;
                branch(page, claim)?;
                page.text(", ")?;
                page.plain_text(text(&r, 13)?.as_bytes(), true)?;
                page.markup(format_args!(
                    r#", until {} unless renewed. <button name="release" value="{id}">Release</button></p></form>"#,
                    overrides::Utc(u64::try_from(store::until(&r, 14)?).map_err(|_| invalid())?)
                ))?;
            }
            page.add(&prs.body)?;
            if !description.is_empty() {
                page.text(r#"<pre class="commit">"#)?;
                page.plain_text(description.as_bytes(), true)?;
                page.text("</pre>")?;
            }
            page.text(r#"<p class="total">Filed by "#)?;
            page.plain_text(text(&r, 8)?.as_bytes(), true)?;
            page.markup(format_args!(", {}. Last changed by ", utc(&r, 9)?))?;
            page.plain_text(text(&r, 10)?.as_bytes(), true)?;
            page.markup(format_args!(", {}.</p>", utc(&r, 11)?))?;
            let typed = again.map_or(Typed::Nothing, |again| again.typed);
            if open {
                forms(page, &areas, (id, version), rank, (area, title, description), typed)
            } else {
                page.markup(format_args!(
                    r#"<form method="post" action="/issue"><button name="reopen" value="{id}.{version}">Reopen</button></form>"#
                ))?;
                // There is no form left to show it in.
                if let Typed::Text { title, text, .. } = typed {
                    page.text(r#"<h2>What you wrote</h2><pre class="commit">"#)?;
                    page.plain_text(title.as_bytes(), true)?;
                    page.text("\n\n")?;
                    page.plain_text(text.as_bytes(), true)?;
                    page.text("</pre>")?;
                }
                Ok(())
            }
        })?;
        Ok(())
    })
    })?;
    if !found {
        return Err(Refused::Missing.into());
    }
    Ok(())
}

fn forms(
    page: &mut Page<'_, impl Reservations>,
    areas: &Areas,
    (id, version): (u64, u64),
    rank: u64,
    (area, title, description): (&str, &str, &str),
    typed: Typed<'_>,
) -> Result<(), Failure> {
    page.markup(format_args!(
        r#"<form method="post" action="/issue"><input type="hidden" name="priority" value="{id}.{version}"><div class="options">"#
    ))?;
    for (at, (word, heading)) in (0..).zip(store::PRIORITIES.iter().zip(HEADINGS)) {
        if at != rank {
            page.markup(format_args!(
                r#"<button name="to" value="{word}">{heading}</button>"#
            ))?;
        }
    }
    page.text("</div></form>")?;
    let (shown, wrote) = match typed {
        Typed::Text { area, title, text } => (" open", (area, title, text)),
        _ => ("", (area, title, description)),
    };
    page.markup(format_args!("<details{shown}><summary>Edit</summary>"))?;
    if !shown.is_empty() {
        page.text("<p>This is what you wrote. Saving it replaces the text above.</p>")?;
    }
    let edited = (wrote.0, Some(area));
    edit(page, areas, (id, version), edited, wrote.1, wrote.2)?;
    let (shown, reason) = match typed {
        Typed::Reason(reason) => (" open", reason),
        _ => ("", ""),
    };
    page.markup(format_args!(
        "</details><details{shown}><summary>Close</summary>"
    ))?;
    close(page, (id, version), reason)?;
    Ok(page.text("</details>")?)
}

fn edit(
    page: &mut Page<'_, impl Reservations>,
    areas: &Areas,
    (id, version): (u64, u64),
    area: (&str, Option<&str>),
    title: &str,
    description: &str,
) -> Result<(), Failure> {
    page.markup(format_args!(
        r#"<form method="post" action="/issue" class="comment"><input type="hidden" name="edit" value="{id}.{version}">"#
    ))?;
    fields(page, areas, area, title, description)?;
    Ok(page.text("<button>Save</button></form>")?)
}

fn close(
    page: &mut Page<'_, impl Reservations>,
    (id, version): (u64, u64),
    reason: &str,
) -> Render {
    page.markup(format_args!(
        r#"<form method="post" action="/issue" class="comment"><input type="hidden" name="close" value="{id}.{version}"><label>Reason<input name="reason" required maxlength="{}" value=""#,
        store::MAX_REASON
    ))?;
    page.escape(reason.as_bytes(), true)?;
    page.text(r#""></label><button>Close issue</button></form>"#)
}

/// What was typed, in its form again, after a failure of the store: this page
/// needs nothing of it. `at` is the issue's, unless it is a new one. A form
/// that was `refused` before the failure was certainly not saved.
fn kept(
    page: &mut Page<'_, impl Reservations>,
    actor: &str,
    (failure, refused): (&Failure, Option<Refused>),
    at: Option<(u64, u64)>,
    typed: Typed<'_>,
) -> Result<&'static str, Failure> {
    page.body.clear();
    outside(page, actor)?;
    page.text(r#"<div class="row"><h1>"#)?;
    match at {
        Some((id, _)) => page.markup(format_args!(r#"<a href="/?issue={id}">#{id}</a>"#))?,
        None => page.text("New issue")?,
    }
    page.text(
        r#"</h1><nav class="tools"><a href="/?issues=open">Issues</a></nav></div><p class="cut">"#,
    )?;
    let status = if let Some(refused) = refused {
        page.markup(format_args!("Not saved: {refused}."))?;
        status_of(refused)
    } else {
        let (status, why) = for_now(failure, true).unwrap_or((
            "500 Internal Server Error",
            "It is not certain that this was saved. Look at the issues before you send it again.",
        ));
        page.text(why)?;
        status
    };
    page.text("</p>")?;
    // The one that was chosen is all that is known of the list.
    let areas = Areas(Vec::new());
    match (typed, at) {
        (Typed::Text { area, title, text }, None) => {
            filing(page, &areas, (area, Some(area)), title, text)?
        }
        (Typed::Text { area, title, text }, Some(at)) => {
            edit(page, &areas, at, (area, Some(area)), title, text)?
        }
        (Typed::Reason(reason), Some(at)) => close(page, at, reason)?,
        (Typed::Nothing, Some(_)) => {}
        _ => return Err(invalid().into()),
    }
    page.text("</main></body></html>")?;
    Ok(status)
}

fn status_of(refused: Refused) -> &'static str {
    match refused {
        Refused::Changed
        | Refused::Closed
        | Refused::Open
        | Refused::Full
        | Refused::Unclaimed
        | Refused::UnknownArea => "409 Conflict",
        _ => "422 Unprocessable Content",
    }
}

/// The open issues a landing of this PR closes.
pub(super) fn named(
    page: &mut Page<'_, impl Reservations>,
    db: &mut Db<'_>,
    ticket: &[u8; 32],
) -> Result<(), Failure> {
    let mut more = None;
    db.query("names_issues", &[Arg::Value(Bytes(ticket))], |r| {
        more = Some(store::flag(&r, 0)?);
        Ok(())
    })?;
    let Some(more) = more else {
        return Ok(());
    };
    let mut lead = "<p>Closes when it lands: ";
    db.query("named_issues", &[Arg::Value(Bytes(ticket))], |r| {
        page.text(lead)?;
        lead = "<br>";
        let number = number(&r, 0)?;
        page.markup(format_args!(r#"<a href="/?issue={number}">#{number} "#))?;
        page.plain_text(text(&r, 1)?.as_bytes(), true)?;
        Ok(page.text("</a>")?)
    })?;
    if lead == "<br>" {
        page.text("</p>")?;
    }
    if more {
        page.text("<p>Its commits name more than 32 issues. Only the first 32 can be closed.</p>")?;
    }
    Ok(())
}

/// What a PR waits for, with a link where the site has a page for it.
pub(super) fn awaited(
    page: &mut Page<'_, impl Reservations>,
    awaits: &awaited::Awaited,
    links: bool,
) -> Result<(), Error> {
    let Some((number, title, more)) = awaits.open() else {
        return page.markup(format_args!("{awaits}"));
    };
    page.text("Waits for ")?;
    if links {
        page.markup(format_args!(r#"<a href="/?issue={number}">"#))?;
    }
    page.markup(format_args!("#{number} "))?;
    page.plain_text(title.as_bytes(), true)?;
    if links {
        page.text("</a>")?;
    }
    page.markup(format_args!("{more}"))
}

/// The PR page's note on the issues its commits wait for: every open one.
pub(super) fn waited(
    page: &mut Page<'_, impl Reservations>,
    db: &mut Db<'_>,
    ticket: &[u8; 32],
    awaits: &awaited::Awaited,
) -> Result<(), Failure> {
    if awaits.holds() {
        page.text(r#"<p class="overview" id="issues">"#)?;
        if awaits.open().is_none() {
            page.markup(format_args!("{awaits}.<br>"))?;
        }
        let mut lead = "Waits until these are closed: ";
        db.query("waited_titles", &[Arg::Value(Bytes(ticket))], |r| {
            page.text(lead)?;
            lead = "";
            let number = number(&r, 0)?;
            page.markup(format_args!(r#"<a href="/?issue={number}">#{number} "#))?;
            page.plain_text(text(&r, 1)?.as_bytes(), true)?;
            Ok(page.text("</a><br>")?)
        })?;
        page.text("Until then it gets no full check and does not land by itself.</p>")?;
    }
    if let Some(own) = awaits.own() {
        page.markup(format_args!("<p>{own}.</p>"))?;
    }
    Ok(())
}

/// The queue page's link, with how many issues wait for the owner.
pub(super) fn link(page: &mut Page<'_, impl Reservations>) -> Result<(), Failure> {
    let mut waiting = 0;
    connect(|db| {
        db.query("issues_waiting", &[], |r| {
            waiting = number(&r, 0)?;
            Ok(())
        })
    })?;
    page.text(r#"<a href="?issues=open">Issues"#)?;
    if waiting != 0 {
        page.markup(format_args!(" ({waiting})"))?;
    }
    Ok(page.text("</a>")?)
}

/// Decode one field into the front of `free` and leave the rest there.
pub(super) fn field<'a>(free: &mut &'a mut [u8], raw: &str) -> Result<&'a str, Failure> {
    let (own, rest) = std::mem::take(free)
        .split_at_mut_checked(raw.len())
        .ok_or(Failure::Usage)?;
    *free = rest;
    let len = feedback::decode(raw, own)?.len();
    let own = own.get_mut(..len).ok_or(Failure::Usage)?;
    let kept = store::unix_lines(own);
    std::str::from_utf8(own.get(..kept).ok_or(Failure::Usage)?).map_err(|_| Failure::Usage)
}

fn at(value: &str) -> Result<(u64, u64), Failure> {
    let (number, version) = value.split_once('.').ok_or(Failure::Usage)?;
    Ok((store::whole(number)?, store::whole(version)?))
}

fn split<'a>(fields: &'a str, next: &str) -> Result<(&'a str, &'a str), Failure> {
    fields.split_once(next).ok_or(Failure::Usage)
}

/// Begin a page that answers a form at `/issue`: one at `/` names itself
/// with a relative link.
pub(super) fn outside(page: &mut Page<'_, impl Reservations>, actor: &str) -> Result<(), Failure> {
    let (before, after) = include_str!("../review.html")
        .split_once(r#"<a href="?">"#)
        .ok_or_else(invalid)?;
    for part in [before, r#"<a href="/">"#, after] {
        page.text(part)?;
    }
    Ok(greet(page, actor, true)?)
}

/// Run the form and name the issue to show, or else write the page that
/// says why not and return its status.
fn apply(
    page: &mut Page<'_, impl Reservations>,
    actor: &str,
    body: &str,
    mut free: &mut [u8],
) -> Result<Result<u64, &'static str>, Failure> {
    let started = std::time::Instant::now();
    let (kind, rest) = split(body, "=")?;
    let mut typed = Typed::Nothing;
    let issue;
    let result = match kind {
        "new" | "edit" => {
            let (value, rest) = split(rest, "&area=")?;
            let (area, rest) = split(rest, "&title=")?;
            let (title, raw) = split(rest, "&text=")?;
            let area = field(&mut free, area)?;
            let title = field(&mut free, title)?;
            let text = field(&mut free, raw)?;
            typed = Typed::Text { area, title, text };
            let named = match (kind, value) {
                ("new", "issue") => None,
                ("edit", value) => Some(at(value)?),
                _ => return Err(Failure::Usage),
            };
            issue = named;
            let area = store::area(area).map_err(|_| Failure::Usage)?;
            Draft::new(title, text)
                .map_err(Failure::Issue)
                .and_then(|draft| match named {
                    None => store::file(area, &draft, store::By::person(actor)),
                    Some(at) => {
                        store::edit(at, area, &draft, store::By::person(actor)).map(|()| at.0)
                    }
                })
        }
        "priority" => {
            let (value, word) = split(rest, "&to=")?;
            let at = at(value)?;
            issue = Some(at);
            store::set_priority(at, word, actor).map(|()| at.0)
        }
        "close" => {
            let (value, raw) = split(rest, "&reason=")?;
            let at = at(value)?;
            issue = Some(at);
            let reason = field(&mut free, raw)?;
            typed = Typed::Reason(reason);
            store::reason(reason)
                .map_err(Failure::Issue)
                .and_then(|reason| store::close(at, reason, store::By::person(actor)))
                .map(|()| at.0)
        }
        "release" => {
            let number = store::whole(rest)?;
            issue = Some((number, 0));
            store::release(number, None, store::By::person(actor)).map(|()| number)
        }
        "reopen" => {
            let at = at(rest)?;
            issue = Some(at);
            store::reopen(at, actor).map(|()| at.0)
        }
        _ => return Err(Failure::Usage),
    };
    let keep = |page: &mut Page<'_, _>, failure: Failure, refused: Option<Refused>| {
        if (matches!(typed, Typed::Nothing) && refused.is_none())
            || matches!(
                failure,
                Failure::Usage | Failure::Issue(_) | Failure::IssueFiled(_)
            )
        {
            return Err(failure);
        }
        log(Some("issue form"), started, &failure);
        Ok(Err(kept(page, actor, (&failure, refused), issue, typed)?))
    };
    let refused = match result {
        Ok(number) => return Ok(Ok(number)),
        Err(Failure::Issue(refused)) if refused != Refused::Missing => refused,
        Err(failure) => return keep(page, failure, None),
    };
    outside(page, actor)?;
    let again = Again { refused, typed };
    let shown = match (issue, typed) {
        (Some((id, _)), _) => one(page, id, Some(&again)),
        (None, Typed::Text { area, title, text }) => file(page, area, title, text, Some(&again)),
        (None, _) => return Err(Failure::Usage),
    };
    if let Err(failure) = shown {
        return keep(page, failure, Some(refused));
    }
    page.text("</main></body></html>")?;
    Ok(Err(status_of(refused)))
}

/// Answer one form to `/issue`.
pub(super) fn submit(out: impl Write, actor: &str, body: &str) -> Result<(), Failure> {
    let started = std::time::Instant::now();
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut page = Page {
        admission: &admission,
        body: Vec::new(),
    };
    let mut scratch = [0; sessions::FORM_MAX];
    match apply(&mut page, actor, body, &mut scratch) {
        Ok(Ok(number)) => redirect(out, After::Issue(number)),
        Ok(Err(status)) => respond(out, status, &page.body),
        Err(Failure::Usage) => respond(out, "400 Bad Request", b"Invalid review request."),
        Err(Failure::Issue(Refused::Missing)) => respond(
            out,
            "404 Not Found",
            b"No such issue. <a href=\"/?issues=open\">Issues</a>",
        ),
        Err(failure) => {
            log(Some("issue form"), started, &failure);
            let other = "It is not certain that this was saved. <a href=\"/?issues=open\">Look at the issues</a> before you send it again.";
            failed(out, &failure, true, other)
        }
    }
}
