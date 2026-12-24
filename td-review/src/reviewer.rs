//! The record a commit message carries: a `Checks:` line in the paragraph of
//! trailers that closes it, naming the checks that ran. The forge keeps the
//! reviews. The `Reviewed-by`, `Review-effort` and `Review-waiver` lines
//! older commits carry beside it are neither needed nor judged.

fn trailer(line: &str) -> Option<(&str, &str)> {
    line.split_once(':').filter(|(key, _)| {
        key.starts_with(|c: char| c.is_ascii_alphabetic())
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

fn checks(line: &str) -> Option<&str> {
    let (key, value) = trailer(line)?;
    key.eq_ignore_ascii_case("checks").then_some(value)
}

/// Whether a line is one of the review lines above.
fn review(line: &str) -> bool {
    trailer(line).is_some_and(|(key, _)| {
        ["reviewed-by", "review-effort", "review-waiver"]
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name))
    })
}

/// What is wrong with a commit's record, if anything is.
pub fn problem(message: &str) -> Option<&'static str> {
    // The subject is no trailer, though `checks: ...` reads like one.
    let body = message
        .trim_end()
        .split_once('\n')
        .map_or("", |(_, rest)| rest);
    let closing = || {
        body.lines()
            .rev()
            .take_while(|line| trailer(line).is_some())
    };
    if closing().find_map(checks).is_none() {
        return Some(if body.lines().any(|line| checks(line).is_some()) {
            "the Checks line does not close the message"
        } else {
            "no Checks line (see DEVELOPMENT.md, Commit messages)"
        });
    }
    if closing().filter_map(checks).any(|v| v.trim().is_empty()) {
        return Some("the Checks line is empty");
    }
    // The forge finds `Fixes #N` only in a paragraph of its own above this
    // one. Older commits passed without the blank line.
    let above = body.lines().rev().nth(closing().count());
    if above.is_none_or(|line| !line.trim().is_empty()) && !closing().any(review) {
        return Some("no blank line above the lines that close the message");
    }
    None
}
