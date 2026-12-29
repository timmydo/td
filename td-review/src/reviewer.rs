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

/// Whether a line names an issue in one of the two forms the forge reads.
fn names_issue(line: &str) -> bool {
    let digits = ["Fixes #", "After: #"]
        .iter()
        .find_map(|form| line.strip_prefix(form));
    digits
        .is_some_and(|n| !n.starts_with('0') && n.parse::<u64>().is_ok_and(|_| !n.starts_with('+')))
}

/// Whether the closing lines, or a paragraph above them where the forge looks
/// for issues, have an `After:` line that it would pass over, so that the
/// commit would land too early.
fn unread_after(body: &str) -> bool {
    let after = |line: &str| {
        let bare = line.strip_prefix("After #");
        bare.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            || trailer(line).is_some_and(|(key, value)| {
                key.eq_ignore_ascii_case("after") && value.trim_start().starts_with('#')
            })
    };
    let mut blocks = body
        .trim_end()
        .rsplit("\n\n")
        .map(|block| block.trim_matches('\n'))
        .filter(|block| !block.is_empty())
        .peekable();
    // Prose among older closing lines makes the forge pass over all of them.
    let closing = blocks.next().unwrap_or_default();
    let read = closing.lines().all(|line| trailer(line).is_some());
    if closing
        .lines()
        .any(|line| after(line) && !(read && names_issue(line)))
    {
        return true;
    }
    let next = blocks.next_if(|block| block.starts_with("Next:"));
    if next.is_some_and(|block| block.lines().any(after)) {
        return true;
    }
    for block in blocks {
        if !block.lines().all(names_issue) {
            return block.lines().any(after);
        }
    }
    false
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
    if unread_after(body) {
        return Some(
            "an After line is not `After: #N` in a paragraph of such lines above the Checks line",
        );
    }
    None
}
