//! A POST names one immutable result and the evidence shown on its page.
use super::*;

fn web_args<'a>(ticket: &'a [u8; 32], actor: &'a str, action: &'a str) -> [Arg<'a>; 4] {
    let stage = if action == "approve" { 1 } else { 2 };
    [
        Arg::Value(Bytes(ticket)),
        Arg::Value(Uint(stage)),
        Arg::Value(Text(action)),
        Arg::Value(Text(actor)),
    ]
}

pub(in super::super) fn commit_both(
    db: &mut Db<'_>,
    ticket: &[u8; 32],
    actor: &str,
    advance: CallIn<'_>,
    waiver: Option<CallIn<'_>>,
    approve: CallIn<'_>,
    land: CallIn<'_>,
) -> Result<bool, Failure> {
    let statement = db.statement("record_web")?;
    let audit = [
        CallIn {
            statement,
            args: &web_args(ticket, actor, "approve"),
        },
        CallIn {
            statement,
            args: &web_args(ticket, actor, "land"),
        },
    ];
    let [first, second] = audit;
    // Keep the generation guard first. A failed landing must leave no
    // approval and no override.
    match waiver {
        Some(waiver) => db.txn(&[advance, waiver, approve, land, first, second]),
        None => db.txn(&[advance, approve, land, first, second]),
    }
}

pub(in super::super) fn commit(
    db: &mut Db<'_>,
    ticket: &[u8; 32],
    actor: Option<&str>,
    action: &str,
    advance: Option<CallIn<'_>>,
    change: CallIn<'_>,
) -> Result<bool, Failure> {
    let Some(actor) = actor else {
        return match advance {
            Some(first) => db.txn(&[first, change]),
            None => db.txn(&[change]),
        };
    };
    let audit = CallIn {
        statement: db.statement("record_web")?,
        args: &web_args(ticket, actor, action),
    };
    match advance {
        Some(first) => db.txn(&[first, change, audit]),
        None => db.txn(&[change, audit]),
    }
}

pub(in super::super) fn audit(
    path: &Path,
    ticket: &[u8; 32],
    mut out: impl Write,
) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (revision, ..) = eligibility(db, ticket)?;
            // An override precedes the approval it permits.
            overrides::read(db, ticket, |revision, actor, reason, at_ms| {
                writeln!(out, "{revision} override {actor} {at_ms} {reason}")?;
                Ok(())
            })?;
            db.query("web_history", &[Arg::Value(Bytes(ticket))], |row| {
                writeln!(
                    out,
                    "{} {} {}",
                    number(&row, 0)?,
                    text(&row, 1)?,
                    text(&row, 2)?
                )?;
                Ok(())
            })?;
            // Nobody acts at an automatic landing: name the approval.
            standing::landed(db, ticket, |by| {
                writeln!(
                    out,
                    "{revision} standing {} {} {} {}",
                    by.actor,
                    by.approved_ms,
                    Id::Sha256(by.ticket),
                    by.landed_ms
                )?;
                Ok(())
            })?;
            Ok(())
        })
    })?;
    Ok(out.flush()?)
}

/// Page states the owner may land without checks.
pub(super) const OVERRIDABLE: &[&str] =
    &["unchecked", "running", "fail", "await-record", "canceled"];

fn bound(check: Option<&Check>) -> Pass {
    Pass {
        attempt: check.map_or(0, |c| c.attempt),
        evidence: check.and_then(|c| c.evidence).unwrap_or([0; 32]),
    }
}

fn binding<'a>(
    buf: &'a mut [u8; 512],
    token: &[u8; 32],
    result: Id,
    state: &str,
    checks: &Checks,
) -> Result<&'a str, Error> {
    let full = bound(Some(&checks.full));
    let record = bound(checks.record.as_ref());
    format_into(
        buf,
        format_args!(
            "{}.{result}.{state}.{}.{}.{}.{}.{}.{}",
            Id::Sha256(*token),
            checks.full.state,
            full.attempt,
            Id::Sha256(full.evidence),
            checks.record.as_ref().map_or("none", |c| c.state),
            record.attempt,
            Id::Sha256(record.evidence)
        ),
    )
    .map_err(|_| Error::Limit)
}

/// `unchecked`: the result holds text the replay merged, and the checks
/// passed before it did. `gate`: what agents' reviews say of it.
#[allow(clippy::too_many_arguments)]
pub(super) fn buttons(
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
    result: Id,
    state: &str,
    checks: &Checks,
    drafts: Option<u64>,
    offer: &automatic::Offer,
    unchecked: bool,
    gate: opinion::Gate,
) -> Render {
    use automatic::Why;
    let mut buf = [0; 512];
    let value = binding(&mut buf, token, result, state, checks)?;
    if let Some(count) = drafts.filter(|n| *n > 0) {
        page.markup(format_args!(r#"<p>Share all {count} drafts with the original task. This closes review for the entire submission and withdraws approval.</p><form method="post" action="?"><button name="share" value="{count}.{value}">Send comments ({count}) and request changes</button></form>"#))?;
    }
    if OVERRIDABLE.contains(&state) {
        offer.show(page, token, result, Why::Unpassed)?;
        page.markup(format_args!(
            r#"<details><summary>Land without checks</summary><p>Your exception to the check requirement applies to these exact commits only. It cancels their running checks, approves them and lands them on main now. The reason stays in the decision history.</p><form method="post" action="?" class="comment"><input type="hidden" name="override" value="{value}"><label>Reason<input name="reason" required maxlength="{}"></label><button>Land without checks</button></form></details>"#,
            overrides::REASON
        ))?;
    }
    if unchecked {
        page.text("<p>Its checks passed before that, so they run again on this result before it lands.</p>")?;
        offer.show(page, token, result, Why::Merged)?;
    } else if state == "pass" && gate.holds() {
        offer.show(page, token, result, Why::Reviews)?;
    }
    if !unchecked && matches!(state, "pass" | "overridden" | "approved") {
        opinions::caution(page, gate)?;
    }
    page.text("<form method=\"post\" action=\"?\">")?;
    let button = |page: &mut Page<'_, _>, name: &str, label: &str| {
        page.markup(format_args!(
            "<button name=\"{name}\" value=\"{value}\">{label}</button>"
        ))
    };
    match state {
        _ if unchecked => (),
        "pass" | "overridden" => {
            button(page, "approve-land", "Approve and land on main")?;
        }
        "approved" => {
            button(page, "land", "Land on main")?;
        }
        _ => (),
    }
    page.text("<details><summary>Other decisions</summary>")?;
    page.text("<p>These actions close the entire submission, including any unselected commits. They withdraw approval, leave the branch intact and do not send comments.</p><div class=\"options\">")?;
    for (name, label) in [
        ("deferred", "Defer"),
        ("changes", "Request changes"),
        ("rejected", "Reject"),
    ] {
        button(page, name, label)?;
    }
    page.text("</div></details></form>")
}

pub(super) fn same_origin(host: &str) -> bool {
    env::var("HTTP_ORIGIN")
        .ok()
        .as_deref()
        .and_then(|s| s.strip_prefix("https://"))
        == Some(host)
        && env::var_os("HTTP_SEC_FETCH_SITE").is_none_or(|site| site == "same-origin")
}

pub(super) fn read(buf: &mut [u8; 1024]) -> Result<&str, Failure> {
    if !env::var("CONTENT_TYPE")
        .is_ok_and(|s| s.eq_ignore_ascii_case("application/x-www-form-urlencoded"))
        || env::var_os("HTTP_TRANSFER_ENCODING").is_some()
        || env::var_os("HTTP_CONTENT_ENCODING").is_some_and(|s| !s.eq_ignore_ascii_case("identity"))
    {
        return Err(Failure::Usage);
    }
    let length = env::var("CONTENT_LENGTH").map_err(|_| Failure::Usage)?;
    if !length.bytes().all(|c| c.is_ascii_digit()) {
        return Err(Failure::Usage);
    }
    let count = length.parse::<usize>().map_err(|_| Failure::Usage)?;
    let body = buf.get_mut(..count).ok_or(Failure::Usage)?;
    io::stdin()
        .lock()
        .read_exact(body)
        .map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof => Failure::Usage,
            _ => Failure::Io(e),
        })?;
    std::str::from_utf8(body).map_err(|_| Failure::Usage)
}

fn parse(value: &str) -> Result<[u8; 32], Failure> {
    let mut fields = value.split('.');
    let mut field = || fields.next().ok_or(Failure::Usage);
    let token = checks::digest(field()?)?;
    let id = field()?;
    if Id::from_hex(Format::Sha1, id).is_none() && Id::from_hex(Format::Sha256, id).is_none() {
        return Err(Failure::Usage);
    }
    if !matches!(
        field()?,
        "approved"
            | "pass"
            | "running"
            | "unchecked"
            | "fail"
            | "await-record"
            | "canceled"
            | "overridden"
    ) {
        return Err(Failure::Usage);
    }
    for record in [false, true] {
        let state = field()?;
        if !(matches!(
            state,
            "pass" | "running" | "unchecked" | "fail" | "canceled"
        ) || (record && state == "none"))
        {
            return Err(Failure::Usage);
        }
        previous_number(field()?)?;
        let evidence = field()?;
        if matches!(state, "pass" | "fail") {
            checks::digest(evidence)?;
        } else if evidence.len() != 64 || !evidence.bytes().all(|b| b == b'0') {
            return Err(Failure::Usage);
        }
    }
    if fields.next().is_some() {
        return Err(Failure::Usage);
    }
    Ok(token)
}

fn snapshot(path: &Path, token: &[u8; 32]) -> Result<(Id, Checks, &'static str), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (checks, state) = read_status(db, token)?;
            if matches!(state, "stale" | "landed") {
                return Err(refs::Error::Stale.into());
            }
            let (format, _) = current(db)?;
            let mut result = None;
            db.query("ticket", &[Arg::Value(Bytes(token))], |row| {
                result = Id::from_hex(format, text(&row, 4)?);
                Ok(())
            })?;
            Ok((result.ok_or_else(invalid)?, checks, state))
        })
    })
}

/// Apply one POST and name the page that shows its result.
pub(super) fn submit(
    admission: &(impl Reservations + Sync),
    path: &Path,
    actor: &str,
    requested: &mut Target,
    body: &str,
    paired: bool,
) -> Result<After, Failure> {
    if let Some(value) = body.strip_prefix("builder=") {
        if paired {
            return Err(Failure::Usage);
        }
        *requested = Target::Builders;
        capacity::edit(path, actor, value)?;
        return Ok(After::Builders);
    }
    if let Some(value) = body.strip_prefix("comment=") {
        return feedback::submit(admission, path, actor, requested, value);
    }
    if let Some(value) = body.strip_prefix("ask=") {
        return opinions::submit(admission, path, actor, requested, value);
    }
    if let Some(value) = body.strip_prefix("override=") {
        let (value, raw) = value.split_once("&reason=").ok_or(Failure::Usage)?;
        let mut scratch = [0; overrides::REASON];
        let reason = overrides::reason(feedback::decode(raw, &mut scratch)?)?;
        let token = parse(value)?;
        *requested = Target::Ticket(Id::Sha256(token));
        let (proposed, checks, state) = snapshot(path, &token)?;
        if value != binding(&mut [0; 512], &token, proposed, state, &checks)?
            || !OVERRIDABLE.contains(&state)
        {
            return Err(refs::Error::Stale.into());
        }
        let mut id = [0; 64];
        let result = format_into(&mut id, format_args!("{proposed}")).map_err(|_| invalid())?;
        land::run(
            admission,
            path,
            &token,
            result,
            land::Intent::OverrideAndLand { actor, reason },
        )?;
        return Ok(After::History(Id::Sha256(token)));
    }
    if let Some(after) = automatic::submit(admission, path, actor, requested, body)? {
        return Ok(after);
    }
    // It waits for the checks, so it binds the commits and not how far
    // their checks have come.
    if let Some(value) = body.strip_prefix("stand=") {
        let (ticket, result) = value.split_once('.').ok_or(Failure::Usage)?;
        let token = checks::digest(ticket)?;
        if Id::from_hex(Format::Sha1, result).is_none()
            && Id::from_hex(Format::Sha256, result).is_none()
        {
            return Err(Failure::Usage);
        }
        *requested = Target::Ticket(Id::Sha256(token));
        standing::create(admission, path, &token, result, actor, |db| {
            let (_, state) = read_status(db, &token)?;
            if matches!(state, "stale" | "landed" | "approved" | "overridden") {
                return Err(refs::Error::Stale.into());
            }
            Ok(())
        })?;
        return Ok(After::Pr(Id::Sha256(token)));
    }
    let (action, value) = body.split_once('=').ok_or(Failure::Usage)?;
    if !matches!(
        action,
        "approve-land" | "land" | "deferred" | "changes" | "rejected" | "share"
    ) {
        return Err(Failure::Usage);
    }
    let (action, value, drafts) = if action == "share" {
        let (count, key) = value.split_once('.').ok_or(Failure::Usage)?;
        ("changes", key, Some(feedback::delivery_count(count)?))
    } else {
        (action, value, None)
    };
    let token = parse(value)?;
    *requested = Target::Ticket(Id::Sha256(token));
    let (proposed, checks, state) = snapshot(path, &token)?;
    if value != binding(&mut [0; 512], &token, proposed, state, &checks)? {
        return Err(refs::Error::Stale.into());
    }
    let mut id = [0; 64];
    let result = format_into(&mut id, format_args!("{}", proposed)).map_err(|_| invalid())?;
    let key = Id::Sha256(token);
    match (action, state) {
        ("approve-land", "pass" | "overridden") | ("land", "approved") => {
            let intent = if state == "overridden" {
                land::Intent::ApproveAndLand {
                    actor,
                    full: Pass::NONE,
                    record: Pass::NONE,
                }
            } else if action == "approve-land" {
                land::Intent::ApproveAndLand {
                    actor,
                    full: bound(Some(&checks.full)),
                    record: bound(checks.record.as_ref()),
                }
            } else {
                land::Intent::Approved(Some(actor))
            };
            land::run(admission, path, &token, result, intent)?;
            Ok(After::History(key))
        }
        ("changes" | "rejected" | "deferred", _) if !matches!(state, "stale" | "landed") => {
            disposition(path, &token, Some(actor), action, &checks, drafts)?;
            // Shared comments lead to the task's handoff.
            Ok(match drafts {
                Some(_) => After::Handoff(key),
                None => After::History(key),
            })
        }
        _ => Err(refs::Error::Stale.into()),
    }
}

pub(super) fn request_changes(path: &Path, token: &[u8; 32], count: u64) -> Result<(), Failure> {
    let (_, checks, _) = snapshot(path, token)?;
    disposition(path, token, None, "changes", &checks, Some(count))
}

fn disposition(
    path: &Path,
    token: &[u8; 32],
    actor: Option<&str>,
    action: &str,
    checks: &Checks,
    drafts: Option<u64>,
) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        let record = checks.record.as_ref();
        let change = CallIn {
            statement: db.statement("disposition")?,
            args: &[
                Arg::Value(Bytes(token)),
                Arg::Value(Bytes(&epoch)),
                Arg::Value(Text(action)),
                Arg::Value(Value::Bool(checks.approval.is_some())),
                Arg::Value(Uint(checks.full.attempt)),
                Arg::Value(Text(checks.full.state)),
                Arg::Value(Uint(record.map_or(0, |c| c.attempt))),
                Arg::Value(Text(record.map_or("none", |c| c.state))),
            ],
        };
        let args = [
            Arg::Value(Bytes(token)),
            Arg::Value(Bytes(&epoch)),
            Arg::Value(Uint(drafts.unwrap_or(0))),
        ];
        let release = if drafts.is_some() {
            if action != "changes" {
                return Err(Failure::Usage);
            }
            Some(CallIn {
                statement: db.statement("deliver_feedback")?,
                args: &args,
            })
        } else {
            None
        };
        if !commit(db, token, actor, action, release, change)? {
            return Err(refs::Error::Stale.into());
        }
        Ok(())
    })
}
