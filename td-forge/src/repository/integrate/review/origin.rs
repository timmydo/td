//! Show the original claim even after a clean replay or later retry.
use super::*;

pub(super) struct Origin {
    job: Id,
    retained: bool,
    assignment: Option<String>,
    ticket: [u8; 32],
    main: Id,
    result: Id,
    tree: Id,
    /// The run of the same check that failed first.
    first: Option<second::First>,
}

pub(super) fn read(
    admission: &impl Reservations,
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
    let mut second = false;
    db.query(
        "job_origin",
        &[
            Arg::Value(Uint(revision)),
            Arg::Value(Bytes(key)),
            Arg::Value(Uint(attempt)),
        ],
        |r| {
            second = stack::flag(&r, 5)?;
            let main = text(&r, 2)?;
            let parse = |s: &str| Id::from_hex(format, s).ok_or_else(invalid);
            origin = Some(Origin {
                assignment: None,
                retained: false,
                job: Id::Sha256(bytes(&r, 0)?),
                ticket: bytes(&r, 1)?,
                main: parse(main)?,
                result: parse(text(&r, 3)?)?,
                tree: parse(text(&r, 4)?)?,
                first: None,
            });
            Ok(())
        },
    )?;
    if let Some(o) = &mut origin {
        if second {
            o.first = second::First::read(admission, db, revision, key)?;
        }
        if let Id::Sha256(job) = o.job {
            o.retained = ready::report_digest(db, &job)?.is_some();
            db.query("job_builder", &[Arg::Value(Bytes(&job))], |r| {
                let name = td_alloc::string_in(admission, text(&r, 0)?)
                    .map_err(|_| refs::Error::Allocation)?;
                o.assignment = Some(name);
                Ok(())
            })?;
        }
    }
    Ok(origin)
}

impl Origin {
    pub(super) fn first(&self) -> Option<&second::First> {
        self.first.as_ref()
    }
}

pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
    origin: Option<Origin>,
    passed: bool,
) -> Render {
    page.text(r#"<div class="tools">"#)?;
    summary(page, token, origin.as_ref(), passed)?;
    page.text("</div>")?;
    inputs(page, origin.as_ref())
}

pub(super) fn summary(
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
    origin: Option<&Origin>,
    passed: bool,
) -> Render {
    let Some(o) = origin else {
        return page.text("<small>Manual attempt</small>");
    };
    if let Some(name) = &o.assignment {
        page.text("<span>Builder <strong>")?;
        page.escape(name.as_bytes(), false)?;
        page.text("</strong></span>")?;
    }
    log::link(page, o.job)?;
    if o.retained {
        page.markup(format_args!(
            "<a href=\"?report={}\">Ready report</a>",
            o.job
        ))?;
    }
    if o.ticket != *token {
        let note = if passed {
            "Reused check"
        } else {
            "Started for another PR"
        };
        page.markup(format_args!(
            "<p>{note} &middot; <a href=\"?history={}\">Original PR</a></p>",
            Id::Sha256(o.ticket)
        ))?;
    }
    Ok(())
}

pub(super) fn inputs(page: &mut Page<'_, impl Reservations>, origin: Option<&Origin>) -> Render {
    let Some(o) = origin else { return Ok(()) };
    page.text("<details><summary>Job inputs</summary>")?;
    if let Some(name) = &o.assignment {
        page.text("<p>Builder <strong>")?;
        page.escape(name.as_bytes(), false)?;
        page.text("</strong></p>")?;
    }
    page.markup(format_args!(
        "<dl>
        <dt>Job</dt><dd><code>{}</code></dd>
        <dt>Main</dt><dd><code>{}</code></dd>
        <dt>Result</dt><dd><code>{}</code></dd>
        <dt>Tree</dt><dd><code>{}</code></dd></dl></details>",
        o.job, o.main, o.result, o.tree
    ))
}
