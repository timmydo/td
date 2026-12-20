//! A private, optional second opinion. Nothing here writes check or approval state.
use super::*;
use td_alloc::SmallText;
mod transport;
pub(crate) use transport::worker;

type Token = [u8; 32];
const MAX_REPORT: usize = 256 << 10;

fn validate(model: &str, cents: u64) -> Result<(), Failure> {
    let (vendor, id) = model.split_once('/').ok_or(Failure::Usage)?;
    check_name(vendor)?;
    check_name(id)?;
    if model.len() > 128 || cents > u64::from(u32::MAX) {
        return Err(Failure::Usage);
    }
    Ok(())
}

fn dollars(buf: &mut [u8; 32], cents: u64) -> Result<&str, Failure> {
    Ok(
        format_into(buf, format_args!("{}.{:02}", cents / 100, cents % 100))
            .map_err(|_| invalid())?,
    )
}

struct Advisor {
    version: u64,
    name: SmallText<64>,
    model: SmallText<128>,
    cents: u64,
}

impl Advisor {
    fn read(r: &Row<'_>) -> Result<Self, Failure> {
        let name = text(r, 1)?;
        let model = text(r, 2)?;
        let cents = number(r, 3)?;
        check_name(name).map_err(|_| invalid())?;
        validate(model, cents).map_err(|_| invalid())?;
        Ok(Self {
            version: number(r, 0)?,
            name: SmallText::copy(name).ok_or_else(invalid)?,
            model: SmallText::copy(model).ok_or_else(invalid)?,
            cents,
        })
    }

    fn describe(&self, page: &mut Page<'_, impl Reservations>) -> Render {
        page.markup(format_args!("<p>Worker <code>{}</code> &middot; requested model <code>{}</code> &middot; high effort &middot; up to USD {}.{:02} per request (policy {})</p>",
            self.name.as_str(), self.model.as_str(), self.cents / 100, self.cents % 100, self.version))
    }
}

fn configured(db: &mut Db<'_>) -> Result<Option<Advisor>, Failure> {
    let mut current = None;
    db.query("advisor", &[], |r| {
        current = Some(Advisor::read(&r)?);
        Ok(())
    })?;
    Ok(current)
}

pub(in crate::repository::integrate) fn run(
    admission: &impl Reservations,
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    match command {
        "serve-advisor" => {
            let (Some(name), None) = (args.next(), args.next()) else {
                return Err(Failure::Usage);
            };
            check_name(arg(&name)?)?;
            transport::serve(admission, path, arg(&name)?, out)
        }
        "advisor" if args.next().is_none() => connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            match configured(db)? {
                None => writeln!(out, "0 - - 0")?,
                Some(a) => writeln!(
                    out,
                    "{} {} {} {}",
                    a.version,
                    a.name.as_str(),
                    a.model.as_str(),
                    a.cents
                )?,
            }
            Ok(out.flush()?)
        }),
        "set-advisor" => {
            let (Some(previous), Some(name), Some(model), Some(cents), None) = (
                args.next(),
                args.next(),
                args.next(),
                args.next(),
                args.next(),
            ) else {
                return Err(Failure::Usage);
            };
            let previous = previous_number(arg(&previous)?)?;
            previous.checked_add(1).ok_or(Failure::Usage)?;
            let (name, model, cents) = (arg(&name)?, arg(&model)?, previous_number(arg(&cents)?)?);
            check_name(name)?;
            validate(model, cents)?;
            connect(|db| {
                Objects::open(path, &db.ready.store_id, false)?;
                apply(
                    db,
                    "configure_advisor",
                    &[
                        Arg::Value(Uint(previous)),
                        Arg::Value(Text(name)),
                        Arg::Value(Text(model)),
                        Arg::Value(Uint(cents)),
                    ],
                )
            })
        }
        _ => Err(Failure::Usage),
    }
}

fn guarded(
    db: &mut Db<'_>,
    token: &Token,
    version: u64,
    op: &str,
    args: &[Arg<'_>],
) -> Result<(), Failure> {
    let epoch = db.ready.store_epoch;
    if !db.txn(&[
        CallIn {
            statement: db.statement("guard_briefing")?,
            args: &[
                Arg::Value(Bytes(token)),
                Arg::Value(Bytes(&epoch)),
                Arg::Value(Uint(version)),
            ],
        },
        CallIn {
            statement: db.statement(op)?,
            args,
        },
    ])? {
        return Err(refs::Error::Stale.into());
    }
    Ok(())
}

pub(super) struct Advice {
    advisor: Advisor,
    request: Option<Request>,
}

struct Request {
    actor: SmallText<64>,
    input: Token,
    state: State,
}

enum State {
    Queued,
    Running,
    Failed,
    Complete(Token),
    Canceled(SmallText<64>),
    Superseded,
    Discarded,
}

impl Advice {
    fn label(&self) -> &'static str {
        match self.request.as_ref().map(|r| &r.state) {
            None => "Preview before sending",
            Some(State::Queued) => "Queued for review",
            Some(State::Running) => "Claimed. Awaiting report. No automatic retry.",
            Some(State::Failed) => "Review failed. No automatic retry.",
            Some(State::Complete(_)) => "Read advisory report",
            Some(State::Canceled(_) | State::Superseded) => "Canceled before dispatch",
            Some(State::Discarded) => "Claimed. Late reports will be discarded.",
        }
    }

    pub(super) fn link(&self, page: &mut Page<'_, impl Reservations>, token: &Token) -> Render {
        page.markup(format_args!(
            "<h2>Optional td-agent review</h2><p><a href=\"?brief={}\">{}</a></p>",
            Id::Sha256(*token),
            self.label()
        ))?;
        self.advisor.describe(page)
    }
}

pub(super) fn lookup(
    db: &mut Db<'_>,
    token: &Token,
    state: &str,
) -> Result<Option<Advice>, Failure> {
    let active = configured(db)?.filter(|a| a.cents > 0 && state != "approved");
    let mut advice = None;
    db.query("briefing", &[Arg::Value(Bytes(token))], |r| {
        let advisor = Advisor::read(&r)?;
        let current = active
            .as_ref()
            .is_some_and(|a| a.version == advisor.version);
        let state = match text(&r, 6)? {
            "complete" => State::Complete(bytes(&r, 7)?),
            "failed" => State::Failed,
            "queued" if current => State::Queued,
            "running" if current => State::Running,
            "queued" => State::Superseded,
            "running" => State::Discarded,
            "canceled" => State::Canceled(SmallText::copy(text(&r, 8)?).ok_or_else(invalid)?),
            _ => return Err(invalid().into()),
        };
        advice = Some(Advice {
            advisor,
            request: Some(Request {
                actor: SmallText::copy(text(&r, 4)?).ok_or_else(invalid)?,
                input: bytes(&r, 5)?,
                state,
            }),
        });
        Ok(())
    })?;
    Ok(advice.or_else(|| {
        active.map(|advisor| Advice {
            advisor,
            request: None,
        })
    }))
}

fn selection(
    admission: &impl Reservations,
    path: &Path,
    token: &Token,
) -> Result<(Ticket, Selected, Advice), Failure> {
    Ticket::load(admission, path, token, |db, _, revision, context, split| {
        let checks = Checks::read(db, revision, &context, token, split)?;
        let state = classify(db, token, true, &checks)?;
        if matches!(state, "stale" | "landed") {
            return Err(refs::Error::Stale.into());
        }
        lookup(db, token, state)?.ok_or(refs::Error::Stale.into())
    })
}

pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    token: &Token,
) -> Result<(), Failure> {
    let key = Id::Sha256(*token);
    let (ticket, selected, advice) = selection(page.admission, path, token)?;
    page.markup(format_args!("<h1>Optional td-agent review</h1><a href=\"?ticket={key}\">Return to submission</a>
        <p>Advisory only. Checks and approval are independent.</p><dl><dt>Ticket</dt><dd><code>{key}</code></dd>
        <dt>Result</dt><dd><code>{}</code></dd></dl>", ticket.result))?;
    advice.advisor.describe(page)?;
    if let Some(req) = &advice.request {
        page.markup(format_args!("<p>{}</p><p>Requested by ", advice.label()))?;
        page.escape(req.actor.as_bytes(), false)?;
        page.markup(format_args!(
            "</p><p>Input SHA-256 <code>{}</code></p>",
            Id::Sha256(req.input)
        ))?;
        if matches!(req.state, State::Queued) {
            page.markup(format_args!(
                "<form method=\"post\" action=\"?\"><button name=\"brief\" value=\"cancel.{key}.{}.{}\">Cancel before dispatch</button></form>",
                advice.advisor.version, Id::Sha256(req.input)
            ))?;
        }
        if let State::Canceled(actor) = &req.state {
            page.text("<p>Canceled by ")?;
            page.escape(actor.as_bytes(), false)?;
            page.text("</p>")?;
        }
        if let State::Complete(digest) = req.state {
            let data = reports::load(
                page.admission,
                selected.objects.external(),
                &digest,
                MAX_REPORT,
            )?;
            page.markup(format_args!(
                "<p>Report SHA-256 <code>{}</code></p><h2>Untrusted model output</h2><pre>",
                Id::Sha256(digest)
            ))?;
            page.review_text(&data, true)?;
            page.text("</pre>")?;
        }
        return Ok(());
    }
    let data = match diff::briefing(page.admission, &ticket, selected) {
        Err(Failure::Pack(Error::Limit | Error::Exceeds(_))) => {
            return Ok(page.text(
                "<p>This selection is binary or exceeds the review limits. Nothing sent.</p>",
            )?)
        }
        result => result?,
    };
    let input = Id::Sha256(Sha256::digest(&data));
    page.markup(format_args!("<p>The worker will send these private commit messages and combined changes to an external model provider. This can incur charges. The worker keeps a private trace.</p>
        <p>Input SHA-256 <code>{input}</code></p><pre>"))?;
    page.review_text(&data, true)?;
    page.markup(format_args!("</pre><form method=\"post\" action=\"?\"><button name=\"brief\" value=\"{key}.{}.{input}\">Send once for up to USD {}</button></form>", advice.advisor.version, dollars(&mut [0;32], advice.advisor.cents)?))?;
    Ok(())
}

pub(super) fn request(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    actor: &str,
    requested: &mut Target,
    value: &str,
) -> Result<(), Failure> {
    let cancel = value.strip_prefix("cancel.");
    let mut parts = cancel.unwrap_or(value).split('.');
    let (Some(token), Some(version), Some(digest), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Failure::Usage);
    };
    let token = checks::digest(token)?;
    let version = revision_number(version)?;
    let digest = checks::digest(digest)?;
    let key = Id::Sha256(token);
    *requested = Target::Ticket(key);
    let (op, result) = if cancel.is_some() {
        ("cancel_briefing", "canceled")
    } else {
        let (ticket, selected, advice) = selection(page.admission, path, &token)?;
        if advice.request.is_some()
            || advice.advisor.version != version
            || Sha256::digest(&diff::briefing(page.admission, &ticket, selected)?) != digest
        {
            return Err(refs::Error::Stale.into());
        }
        ("request_briefing", "queued")
    };
    page.markup(format_args!(
        "<h1>Advisory review {result}</h1><a href=\"?brief={key}\">Check status</a>"
    ))?;
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        guarded(
            db,
            &token,
            version,
            op,
            &[
                Arg::Value(Bytes(&token)),
                Arg::Value(Text(actor)),
                Arg::Value(Bytes(&digest)),
            ],
        )
    })
}
