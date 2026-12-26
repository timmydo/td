//! Revision-pinned drafts become visible to the original task only on release.
use super::*;

const MAX: u64 = 16;
const MESSAGE: usize = 256;
pub(super) const PATH_LIMIT: usize = 1024;

pub(super) fn list(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
    live: bool,
) -> Result<(u64, Option<u64>), Failure> {
    let mut sent = None;
    let mut count = 0;
    let args = &[Arg::Value(Bytes(token))];
    db.query("comment_delivery", args, |row| {
        sent = Some(number(&row, 0)?);
        Ok(())
    })?;
    db.query("comments", args, |row| {
        if count == 0 {
            match sent {
                Some(n) => page.markup(format_args!(
                    "<h2>Sent to the task &middot; delivery {n}</h2>"
                ))?,
                None => page.text("<h2>Private draft comments</h2>")?,
            }
        }
        count = number(&row, 0)?;
        let step = number(&row, 2)?;
        let file = number(&row, 3)?;
        let Some(Bytes(path)) = row.get(4) else {
            return Err(invalid().into());
        };
        page.text("<article><div>")?;
        if live {
            page.markup(format_args!(
                "<a href=\"?pr={}&amp;step={step}&amp;file={file}\">",
                Id::Sha256(*token)
            ))?;
        }
        page.text("<bdi>")?;
        page.review_text(path, false)?;
        page.text("</bdi>")?;
        if live {
            page.text("</a>")?;
        }
        if step == 0 {
            page.text(" &middot; Combined")?;
        } else {
            page.markup(format_args!(" &middot; Commit {step}"))?;
        }
        let side = match text(&row, 5)? {
            "new" => "After",
            "old" => "Before",
            _ => return Err(invalid().into()),
        };
        page.markup(format_args!(
            " &middot; {side} line {}<p>",
            number(&row, 7)?
        ))?;
        page.review_text(text(&row, 8)?.as_bytes(), true)?;
        page.text("</p><small>Drafted by ")?;
        let author = text(&row, 1)?;
        page.escape(
            if author.is_empty() {
                b"local operator"
            } else {
                author.as_bytes()
            },
            false,
        )?;
        page.text("</small></div></article>")?;
        Ok(())
    })?;
    Ok((count, sent))
}

pub(super) fn form(
    page: &mut Page<'_, impl Reservations>,
    key: Id,
    choice: diff::FileChoice,
    count: u64,
) -> Render {
    if count >= MAX {
        return page.text("<p>Draft limit reached. Return to the review to request changes.</p>");
    }
    page.markup(format_args!(r#"<h2>Comment on a line</h2><form class="comment" method="post" action="?">
<input type="hidden" name="comment" value="{key}.{count}.{}.{}">
<label>Side <select name="side"><option value="new">After (right)</option><option value="old">Before (left)</option></select></label>
<label>Line <input type="number" name="line" min="1" max="4096" required></label>
<label>Comment <input type="text" name="note" required maxlength="{MESSAGE}" autocomplete="off"></label>
<small>Up to {MESSAGE} UTF-8 bytes. Drafts stay in private history. Send them together from the review page.</small>
<button>Save draft</button></form>"#,choice.step,choice.file))
}

struct Draft<'a> {
    previous: u64,
    file: diff::FileChoice,
    side: &'a str,
    line: u64,
    message: &'a str,
}

impl Draft<'_> {
    fn save(
        &self,
        admission: &impl Reservations,
        path: &Path,
        token: &[u8; 32],
        actor: &str,
    ) -> Result<(), Failure> {
        if self.previous >= MAX
            || self.file.file == 0
            || !matches!(self.side, "old" | "new")
            || self.line > 4096
        {
            return Err(Failure::Usage);
        }
        let (ticket, selected, ()) = Ticket::view(admission, path, token, |db, _, lease| {
            let checks = lease.checks(db, token)?;
            if matches!(lease_state(db, token, lease, &checks)?, "stale" | "landed") {
                return Err(refs::Error::Stale.into());
            }
            Ok(())
        })?;
        let mut anchor = [0; PATH_LIMIT];
        let (name, blob) = diff::anchor(
            admission,
            &ticket,
            selected,
            self.file,
            self.side,
            self.line,
            &mut anchor,
        )?;
        let mut id = [0; 64];
        let oid = format_into(&mut id, format_args!("{blob}")).map_err(|_| invalid())?;
        connect(|db| {
            let epoch = db.ready.store_epoch;
            if db.ready.store_id != ticket.ready.store_id || epoch != ticket.ready.store_epoch {
                return Err(refs::Error::Stale.into());
            }
            Objects::open(path, &db.ready.store_id, false)?;
            let args = [
                Arg::Value(Bytes(token)),
                Arg::Value(Bytes(&epoch)),
                Arg::Value(Uint(self.previous)),
                Arg::Value(Text(actor)),
                Arg::Value(Uint(self.file.step as u64)),
                Arg::Value(Uint(self.file.file as u64)),
                Arg::Value(Bytes(name)),
                Arg::Value(Text(self.side)),
                Arg::Value(Text(oid)),
                Arg::Value(Uint(self.line)),
                Arg::Value(Text(self.message)),
            ];
            stack::bound(db, token, |db, guard| {
                let add = CallIn {
                    statement: db.statement("add_comment")?,
                    args: &args,
                };
                db.txn(&[guard, add]).map(drop)
            })
        })
    }
}

/// Decode one form-encoded field into UTF-8 that fits `scratch`.
pub(super) fn decode<'a>(raw: &str, scratch: &'a mut [u8]) -> Result<&'a str, Failure> {
    let mut bytes = raw.bytes();
    let mut len = 0;
    while let Some(b) = bytes.next() {
        let c = match b {
            b'+' => b' ',
            b'%' => {
                let mut digit = || {
                    bytes
                        .next()
                        .and_then(|c| char::from(c).to_digit(16))
                        .ok_or(Failure::Usage)
                };
                (digit()? * 16 + digit()?) as u8
            }
            b'_' | b'-' | b'*' | b'.' | b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => b,
            _ => return Err(Failure::Usage),
        };
        *scratch.get_mut(len).ok_or(Failure::Usage)? = c;
        len += 1;
    }
    std::str::from_utf8(scratch.get(..len).ok_or(Failure::Usage)?).map_err(|_| Failure::Usage)
}

pub(super) fn delivery_count(s: &str) -> Result<u64, Failure> {
    let count = revision_number(s)?;
    if count > MAX {
        return Err(Failure::Usage);
    }
    Ok(count)
}

fn position(s: &str) -> Result<usize, Failure> {
    usize::try_from(previous_number(s)?).map_err(|_| Failure::Usage)
}

/// Save a draft; its file page then lists it.
pub(super) fn submit(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    requested: &mut Target,
    value: &str,
) -> Result<After, Failure> {
    let (key, fields) = value.split_once("&side=").ok_or(Failure::Usage)?;
    let (side, fields) = fields.split_once("&line=").ok_or(Failure::Usage)?;
    let (line, note) = fields.split_once("&note=").ok_or(Failure::Usage)?;
    let mut fields = key.split('.');
    let (Some(key), Some(previous), Some(step), Some(file), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(Failure::Usage);
    };
    let token = checks::digest(key)?;
    *requested = Target::Ticket(Id::Sha256(token));
    let mut scratch = [0; MESSAGE];
    let draft = Draft {
        previous: previous_number(previous)?,
        file: diff::FileChoice {
            step: position(step)?,
            file: position(file)?,
        },
        side,
        line: revision_number(line)?,
        message: ssh::task::note(decode(note, &mut scratch)?, MESSAGE)?,
    };
    draft.save(admission, path, &token, actor)?;
    Ok(After::File(
        Id::Sha256(token),
        draft.file.step,
        draft.file.file,
    ))
}

pub(in crate::repository::integrate) fn run(
    admission: &impl Reservations,
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    out: impl Write,
) -> Result<(), Failure> {
    let key = args.next().ok_or(Failure::Usage)?;
    let token = checks::digest(arg(&key)?)?;
    if command == "feedback" {
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        return ssh::mail::inspect(path, &token, out);
    }
    let count = args.next().ok_or(Failure::Usage)?;
    if command == "request-changes" {
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        return actions::request_changes(path, &token, delivery_count(arg(&count)?)?);
    }
    let (Some(step), Some(file), Some(side), Some(line), None) = (
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
    ) else {
        return Err(Failure::Usage);
    };
    let mut scratch = [0; MESSAGE + 2];
    let draft = Draft {
        previous: previous_number(arg(&count)?)?,
        file: diff::FileChoice {
            step: position(arg(&step)?)?,
            file: position(arg(&file)?)?,
        },
        side: arg(&side)?,
        line: revision_number(arg(&line)?)?,
        message: ssh::task::stdin(&mut scratch)?,
    };
    draft.save(admission, path, &token, "")
}
