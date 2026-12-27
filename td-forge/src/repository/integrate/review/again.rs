//! What a check's first run failed at, where the forge ran it once more.
use super::*;

/// How the check stands, now that it is or was run again.
pub(super) fn words(state: &str) -> &'static str {
    match state {
        "again" => "Failed once, waiting to run again",
        "running" => "Failed once, running again",
        "pass" => "Failed once, passed when it ran again",
        "canceled" => "Failed once; the run after that ended without a result",
        _ => "Failed, and failed again",
    }
}

/// The steps and tests that failed first, and the branches of the group that
/// change what these test. Submitted code names the tests.
pub(super) fn tell(
    page: &mut Page<'_, impl Reservations>,
    first: &second::First,
    state: &str,
) -> Render {
    page.markup(format_args!(
        r#"<div class="again"><p><strong>{}.</strong> <a href="?log={}">Log of the first run</a></p><p>What failed first:</p><ul>"#,
        words(state),
        Id::Sha256(first.job)
    ))?;
    for (kind, name) in first
        .steps()
        .map(|s| ("", s))
        .chain(first.tests().map(|t| ("test ", t)))
    {
        page.markup(format_args!("<li>{kind}<code>"))?;
        page.escape(name.as_bytes(), false)?;
        page.text("</code></li>")?;
    }
    if first.more() {
        page.text("<li>and more, which the log has</li>")?;
    }
    page.text("</ul>")?;
    if first.branches().next().is_some() {
        page.text("<p>Changed in this group by ")?;
        automatic::names(page, first.branches())?;
        page.text(": it may be a rare fault of that change.</p>")?;
    }
    page.text("</div>")
}
