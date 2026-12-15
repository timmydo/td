//! Show the original claim even after a clean replay or later retry.
use super::*;

pub(super) struct Origin {
    job: Id,
    ticket: [u8; 32],
    main: Id,
    result: Id,
    tree: Id,
}

pub(super) fn read(
    db: &mut Db<'_>,
    format: Format,
    revision: u64,
    key: &[u8; 32],
    attempt: u64,
) -> Result<Option<Origin>, Failure> {
    if attempt == 0 {
        return Ok(None);
    }
    let mut origin = None;
    db.query(
        "job_origin",
        &[
            Arg::Value(Uint(revision)),
            Arg::Value(Bytes(key)),
            Arg::Value(Uint(attempt)),
        ],
        |r| {
            let main = text(&r, 2)?;
            let parse = |s: &str| Id::from_hex(format, s).ok_or_else(invalid);
            origin = Some(Origin {
                job: Id::Sha256(bytes(&r, 0)?),
                ticket: bytes(&r, 1)?,
                main: parse(main)?,
                result: parse(text(&r, 3)?)?,
                tree: parse(text(&r, 4)?)?,
            });
            Ok(())
        },
    )?;
    Ok(origin)
}

pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
    origin: Option<Origin>,
    passed: bool,
) -> Render {
    let Some(o) = origin else {
        return page.text("<p>Manual attempt</p>");
    };
    if o.ticket != *token {
        let note = if passed {
            "Reused check"
        } else {
            "Check started for another ticket"
        };
        page.markup(format_args!(
            "<p>{note} &middot; <a href=\"?history={}\">Original ticket</a></p>",
            Id::Sha256(o.ticket)
        ))?;
    }
    page.markup(format_args!(
        "<details><summary>Job inputs</summary><dl>
        <dt>Job</dt><dd><code>{}</code></dd>
        <dt>Main</dt><dd><code>{}</code></dd>
        <dt>Result</dt><dd><code>{}</code></dd>
        <dt>Tree</dt><dd><code>{}</code></dd></dl></details>",
        o.job, o.main, o.result, o.tree
    ))
}
