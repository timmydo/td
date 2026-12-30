//! "Land all when ready": the approvals of one click, each given as its own
//! button gives it (DESIGN.md, "Several at once").
use super::*;
use std::time::{Duration, Instant};

/// Starts the form's body.
pub(super) const NAME: &str = "stand-all";
/// How long approvals are started for one click. The gateway waits 30 seconds
/// for the answer. The last approval can use the 15 that are left: a store
/// that refuses it is asked until 20 are over, and that last time answers
/// within 5.
const TIME: Duration = Duration::from_secs(15);
/// The longest word, two SHA-256 IDs and what parts them.
const LINE: usize = 16 + 2 * 64 + 3;

/// What became of a PR, as the list of a click has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Came {
    Approved,
    /// By an approval from before the click.
    Stood,
    Landed,
    Deleted,
    Decided,
    Closed,
    /// It is not the one shown any more, as after a restore.
    Changed,
    Indexing,
    /// The store has no room for this one, or for one before it.
    Room,
    /// As `Room`, of a store that is busy.
    Busy,
    Failed,
    /// `TIME` was over.
    Later,
}

impl Came {
    const ALL: &[(&str, Self)] = &[
        ("approved", Self::Approved),
        ("stood", Self::Stood),
        ("landed", Self::Landed),
        ("deleted", Self::Deleted),
        ("decided", Self::Decided),
        ("closed", Self::Closed),
        ("changed", Self::Changed),
        ("indexing", Self::Indexing),
        ("room", Self::Room),
        ("busy", Self::Busy),
        ("failed", Self::Failed),
        ("later", Self::Later),
    ];

    fn word(self) -> &'static str {
        let mut all = Self::ALL.iter();
        all.find(|(_, came)| *came == self).map_or("", |(w, _)| w)
    }

    fn says(self) -> &'static str {
        use standing::Refused;
        match self {
            Self::Approved => "Approved to land when ready.",
            Self::Stood => "It was approved to land when ready before.",
            Self::Landed => Refused::Landed.why(),
            Self::Deleted => Refused::Deleted.why(),
            Self::Decided => Refused::Decided.why(),
            Self::Closed => Refused::Closed.why(),
            Self::Changed => "Not approved: the forge no longer has it as the queue showed it. Look at the queue again.",
            Self::Indexing => "Not approved yet: the forge was indexing the repository, which takes some minutes.",
            Self::Room => "Not approved yet: the forge's store has no room now.",
            Self::Busy => "Not approved yet: the forge's store was busy.",
            Self::Failed => "Not approved: the forge could not do it, and its log says why.",
            Self::Later => "Not approved yet: there were too many for one answer.",
        }
    }

    fn approves(self) -> bool {
        matches!(self, Self::Approved | Self::Stood)
    }

    /// Whether the same request may go through later.
    fn open(self) -> bool {
        self.waits() || matches!(self, Self::Indexing | Self::Failed | Self::Later)
    }

    /// Whether the store refused it for now, as it would the next one.
    fn waits(self) -> bool {
        matches!(self, Self::Room | Self::Busy)
    }
}

/// The form for these PRs, in this order, or for as many as it can carry.
fn button<'a, I: Iterator<Item = (&'a [u8; 32], Id)>>(
    page: &mut Page<'_, impl Reservations>,
    list: impl Fn() -> I,
    label: &str,
) -> Render {
    let mut hex = [0; LINE];
    let mut length = |(ticket, result): (&[u8; 32], Id)| {
        let one = format_into(&mut hex, format_args!("{}.{result}.", Id::Sha256(*ticket)));
        one.map(str::len).map_err(|_| Error::Limit)
    };
    let mut left = sessions::FORM_MAX.saturating_sub(NAME.len());
    let (mut all, mut fit) = (0, 0);
    for pr in list() {
        let one = length(pr)?;
        all += 1;
        if one <= left && fit + 1 == all {
            left -= one;
            fit = all;
        }
    }
    page.markup(format_args!(
        r#"<form class="act" method="post" action="{}"><button name="{NAME}" value=""#,
        sessions::FORM_PATH
    ))?;
    for (at, (ticket, result)) in list().take(fit).enumerate() {
        let dot = if at == 0 { "" } else { "." };
        page.markup(format_args!("{dot}{}.{result}", Id::Sha256(*ticket)))?;
    }
    if fit == all {
        page.markup(format_args!(r#"">{label} ({all})</button></form>"#))
    } else {
        page.markup(format_args!(
            r#"">{label} (the first {fit} of {all})</button></form>"#
        ))
    }
}

/// The queue's button for every PR that still needs the owner's approval. One
/// alone has its own.
pub(super) fn offer(
    page: &mut Page<'_, impl Reservations>,
    items: &[queue::Item],
    marks: &[Mark],
) -> Result<(), Failure> {
    let list = lacking(page.admission, items, marks)?;
    if list.len() < 2 {
        return Ok(());
    }
    let prs = || {
        let prepared = list.iter().filter_map(|item| item.prepared.as_ref());
        prepared.map(|p| (&p.ticket, p.result))
    };
    page.text(r#"<div class="overview" id="all">"#)?;
    button(page, prs, "Land all when ready")?;
    page.text("<p>Approves each PR on this page that has a \"Land when ready\" button, as if you pressed them all. A PR that comes later is not among them.</p></div>")?;
    Ok(())
}

/// The open PRs without the owner's approval that can take it, each after
/// those it is on.
pub(in super::super) fn lacking<'a>(
    admission: &impl Reservations,
    items: &'a [queue::Item],
    marks: &[Mark],
) -> Result<Vec<&'a queue::Item>, Failure> {
    let approved = |item: &queue::Item| marks.iter().any(|m| m.consent.topic == item.name);
    let mut list = Vec::new();
    for item in items {
        if automatic::offered(item) && !approved(item) {
            td_alloc::push_in(admission, &mut list, item).map_err(|_| refs::Error::Allocation)?;
        }
    }
    list.sort_unstable_by_key(|item| item.line());
    Ok(list)
}

fn approve(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    ticket: &[u8; 32],
    result: &str,
) -> Came {
    use standing::Refused;
    match standing::create(admission, path, ticket, result, actor, |_| Ok(())) {
        Ok(Ok(given)) if given.stands => Came::Stood,
        Ok(Ok(_)) => Came::Approved,
        Ok(Err(Refused::Landed)) => Came::Landed,
        Ok(Err(Refused::Deleted)) => Came::Deleted,
        Ok(Err(Refused::Decided)) => Came::Decided,
        Ok(Err(Refused::Closed)) => Came::Closed,
        Err(
            Failure::Refs(refs::Error::Stale)
            | Failure::MissingCandidate
            | Failure::CandidateMismatch,
        ) => Came::Changed,
        Err(Failure::Indexing) => Came::Indexing,
        Err(e) => {
            log(Some("land all when ready"), Instant::now(), &e);
            match e.passing() {
                Some(Passing::Room) => Came::Room,
                Some(Passing::Busy) => Came::Busy,
                None => Came::Failed,
            }
        }
    }
}

/// TICKET.RESULT of each PR, one after the other.
fn parse<'a>(
    admission: &impl Reservations,
    value: &'a str,
) -> Result<Vec<([u8; 32], &'a str)>, Failure> {
    let mut list = Vec::new();
    let mut fields = value.split('.');
    while let Some(ticket) = fields.next() {
        let result = fields.next().ok_or(Failure::Usage)?;
        let pr = (standing::seen(ticket, result)?, result);
        td_alloc::push_in(admission, &mut list, pr).map_err(|_| refs::Error::Allocation)?;
    }
    Ok(list)
}

/// Approve each PR of the form, whatever becomes of the others, and keep what
/// came of it for the page that the browser is sent to.
fn run(path: &Path, actor: &str, value: &str) -> Result<Id, Failure> {
    let admission = &td_alloc::Alloc::UNLIMITED;
    let started = Instant::now();
    let list = parse(admission, value)?;
    let mut kept = Vec::new();
    let mut waited = None;
    for (ticket, result) in &list {
        let came = match waited {
            Some(came) => came,
            None if started.elapsed() < TIME => approve(admission, path, actor, ticket, result),
            None => Came::Later,
        };
        waited = Some(came).filter(|came| came.waits());
        let mut line = [0; LINE];
        let line = format_into(
            &mut line,
            format_args!("{} {} {result}\n", came.word(), Id::Sha256(*ticket)),
        );
        let line = line.map_err(|_| invalid())?.as_bytes();
        td_alloc::extend_from_slice_in(admission, &mut kept, line)
            .map_err(|_| refs::Error::Allocation)?;
    }
    let mut id = [0; 32];
    td_primitives::random::fill(&mut id).map_err(|_| io::Error::other("list ID"))?;
    notes::APPROVED.keep(path, &id, &kept)?;
    Ok(Id::Sha256(id))
}

/// Answer the form.
pub(super) fn submit(
    out: impl Write,
    path: &Path,
    actor: &str,
    value: &str,
) -> Result<(), Failure> {
    let started = Instant::now();
    match run(path, actor, value) {
        Ok(id) => redirect(out, After::Approved(id)),
        Err(Failure::Usage) => respond(out, "400 Bad Request", b"Invalid review request."),
        Err(e) => {
            log(Some("land all when ready"), started, &e);
            let other =
                "What was approved could not be listed. <a href=\"/\">The queue</a> shows it.";
            failed(out, &e, true, other)
        }
    }
}

/// What came of one click, and what stands of it now.
pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    id: &str,
) -> Result<(), Failure> {
    let id = checks::digest(id)?;
    let kept = notes::APPROVED.read(page.admission, path, &id)?;
    let Some(kept) = kept else {
        page.text(r#"<p>What came of that click is no longer kept. <a href="?">The queue</a> shows which PRs are approved.</p>"#)?;
        return Ok(());
    };
    let mut list = Vec::new();
    for line in std::str::from_utf8(&kept).map_err(|_| invalid())?.lines() {
        let mut words = line.split(' ');
        let mut word = || words.next().ok_or_else(invalid);
        let (came, ticket, result) = (word()?, word()?, word()?);
        let came = Came::ALL.iter().find(|(w, _)| *w == came);
        let result = group::id(result)?;
        let one = (came.ok_or_else(invalid)?.1, checks::digest(ticket)?, result);
        td_alloc::push_in(page.admission, &mut list, one).map_err(|_| refs::Error::Allocation)?;
    }
    page.text(r#"<div class="row"><h1>Land all when ready</h1><nav class="tools"><a href="?">Queue</a></nav></div>"#)?;
    let given = list.iter().filter(|(came, ..)| came.approves()).count();
    page.markup(format_args!(
        "<p>{given} of {} approved. Each lands by itself once its checks pass and an agent's review allows it.</p>",
        list.len()
    ))?;
    if list.iter().any(|(came, ..)| came.open()) {
        let open = || list.iter().filter(|(came, ..)| came.open());
        let again = || open().map(|(_, ticket, result)| (ticket, *result));
        button(page, again, "Try the others again")?;
    }
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            for (came, ticket, _) in &list {
                row(page, db, *came, ticket)?;
            }
            Ok(())
        })
    })
}

fn row(
    page: &mut Page<'_, impl Reservations>,
    db: &mut Db<'_>,
    came: Came,
    ticket: &[u8; 32],
) -> Result<(), Failure> {
    let epoch = db.ready.store_epoch;
    let mut found = None;
    let args = [Arg::Value(Bytes(ticket)), Arg::Value(Bytes(&epoch))];
    db.query("approvable", &args, |r| {
        let topic = td_alloc::string_in(page.admission, text(&r, 0)?)
            .map_err(|_| refs::Error::Allocation)?;
        // One pushed anew under the same name is another branch.
        let lives = stack::flag(&r, 3)? && stack::flag(&r, 4)?;
        found = Some((topic, number(&r, 2)?, lives));
        Ok::<_, Failure>(())
    })?;
    page.text(r#"<article class="branch"><div>"#)?;
    let Some((topic, revision, lives)) = found else {
        // A restore took it away.
        page.markup(format_args!("<code>{}</code>", Id::Sha256(*ticket)))?;
        page.markup(format_args!(
            "<small>{}</small></div></article>",
            came.says()
        ))?;
        return Ok(());
    };
    page.markup(format_args!(
        "<a href=\"{:#}\">",
        After::Row(Spot::of(&topic))
    ))?;
    branch(page, &topic)?;
    page.markup(format_args!("</a><small>{}", came.says()))?;
    let consent = match came.approves() && lives {
        true => standing::of_branch(page.admission, db, &topic)?,
        false => None,
    };
    match &consent {
        Some(consent) if consent.revision != revision => {
            page.text(" It was pushed again since the queue showed it, and that is covered too.")?;
        }
        None if came.approves() => page.text(" That approval has ended since.")?,
        _ => {}
    }
    page.text("</small></div>")?;
    if let Some(consent) = &consent {
        page.text(r#"<form class="act" method="post" action="?">"#)?;
        automatic::button(page, consent, "cancel", "Cancel")?;
        page.text("</form>")?;
    }
    Ok(page.text("</article>")?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const ALL: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

    fn shown(count: usize, result: Id) -> String {
        let mut page = Page {
            admission: &ALL,
            body: Vec::new(),
        };
        let ticket = [7; 32];
        let list = || std::iter::repeat_n((&ticket, result), count);
        button(&mut page, list, "All").ok().unwrap();
        String::from_utf8(page.body).unwrap()
    }

    #[test]
    fn a_form_carries_what_the_gateway_takes_and_says_how_many() {
        for (result, most) in [(Id::Sha1([1; 20]), 309), (Id::Sha256([1; 32]), 251)] {
            for count in [1, 2, most, most + 1, 1024] {
                let html = shown(count, result);
                let (_, value) = html.split_once("value=\"").unwrap();
                let (value, label) = value.split_once('"').unwrap();
                assert!(NAME.len() + 1 + value.len() <= sessions::FORM_MAX);
                let list = parse(&ALL, value).ok().unwrap();
                assert_eq!(list.len(), count.min(most));
                let result = result.to_string();
                assert!(list.iter().all(|pr| *pr == ([7; 32], &*result)));
                let says = match count > most {
                    true => format!(">All (the first {most} of {count})<"),
                    false => format!(">All ({count})<"),
                };
                assert!(label.contains(&says), "{label}");
            }
        }
    }

    #[test]
    fn a_form_of_anything_else_is_refused_whole() {
        let ticket = "7".repeat(64);
        let result = "1".repeat(40);
        let one = format!("{ticket}.{result}");
        assert!(parse(&ALL, &format!("{one}.{one}")).is_ok());
        for bad in [
            String::new(),
            ticket.clone(),
            format!("{one}."),
            format!("{one}.{ticket}"),
            format!("{one}.{result}.{ticket}"),
            format!("{one}&on=queue"),
        ] {
            assert!(matches!(parse(&ALL, &bad), Err(Failure::Usage)), "{bad}");
        }
    }

    #[test]
    fn each_outcome_has_a_word_of_its_own() {
        for (at, (word, came)) in Came::ALL.iter().enumerate() {
            assert_eq!(came.word(), *word);
            assert!(!came.says().is_empty() && word.len() < 16);
            let same = Came::ALL.iter().position(|(w, _)| w == word);
            assert_eq!(same, Some(at));
        }
    }
}
