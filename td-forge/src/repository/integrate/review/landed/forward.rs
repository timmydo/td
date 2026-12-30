//! "Fix forward": an issue about something that landed (DESIGN.md, "Fix
//! forward"). The issue is the only record of it: the first line of its text
//! says which landing it is about.
use super::*;
use crate::repository::issues::{self as store, Draft, Refused};
use td_git::pack::Revision;

/// What a form's body begins with.
pub(in super::super) const NAME: &str = "fix=";
pub(super) const LEAD: &str = "Landed PR: ";
pub(super) const COMMIT: &str = ", commit ";
/// The issues of one landing that its entry links.
const SHOWN: usize = 8;
/// What "and N more" below a list may take.
const MORE: usize = 32;

/// A commit as pages show it.
pub(in super::super) struct Short(pub(in super::super) Id);

impl std::fmt::Display for Short {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.0.as_bytes().iter().take(6) {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl Short {
    fn is(&self, text: &str) -> bool {
        let mut buf = [0; 16];
        format_into(&mut buf, format_args!("{self}")).is_ok_and(|own| own == text)
    }
}

/// The branch and the commit that the first line of an issue's text names.
fn names(text: &str) -> Option<(&str, &str)> {
    let line = text.lines().next()?.trim_end();
    line.strip_prefix(LEAD)?.rsplit_once(COMMIT)
}

/// An issue about a landing.
pub(super) struct Issue {
    /// Of the landing.
    generation: u64,
    number: u64,
    title: String,
    /// The branch it is worked on in, or closed.
    state: Option<String>,
}

/// The issues about the landings of a page, the open ones first. This reads
/// the text of every open one and of the 1,024 closed last, as a search does.
pub(super) fn about(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    list: &[Landing],
) -> Result<Vec<Issue>, Failure> {
    if list.is_empty() {
        return Ok(Vec::new());
    }
    let short = |_| refs::Error::Allocation;
    let mut issues = Vec::new();
    let mut take =
        |text: &str, number: u64, title: &str, claim: Option<&str>| -> Result<(), Failure> {
            let Some((topic, commit)) = names(text) else {
                return Ok(());
            };
            let same = |l: &&Landing| store::short(&l.topic) == topic && Short(l.to).is(commit);
            let Some(landing) = list.iter().find(same) else {
                return Ok(());
            };
            let issue = Issue {
                generation: landing.generation,
                number,
                title: td_alloc::string_in(admission, title).map_err(short)?,
                state: claim
                    .map(|claim| td_alloc::string_in(admission, claim).map_err(short))
                    .transpose()?,
            };
            Ok(td_alloc::push_in(admission, &mut issues, issue).map_err(short)?)
        };
    let stale = store::stale(db)?;
    db.query("issue_texts", &[stale], |r| {
        take(
            text(&r, 5)?,
            number(&r, 0)?,
            text(&r, 3)?,
            Some(text(&r, 4)?),
        )
    })?;
    db.query("issue_texts_closed", &[], |r| {
        take(text(&r, 4)?, number(&r, 0)?, text(&r, 3)?, None)
    })?;
    Ok(issues)
}

/// What an entry says of its issues, and the form for one more.
pub(super) fn entry(
    page: &mut Page<'_, impl Reservations>,
    landing: &Landing,
    issues: &[Issue],
    before: Option<u64>,
) -> Render {
    let mine = || issues.iter().filter(|i| i.generation == landing.generation);
    for issue in mine().take(SHOWN) {
        let number = issue.number;
        page.markup(format_args!(
            r#"<p>Fix forward: <a href="/?issue={number}">#{number} "#
        ))?;
        page.plain_text(issue.title.as_bytes(), true)?;
        page.text("</a> &middot; ")?;
        match issue.state.as_deref() {
            None => page.text("closed")?,
            Some("") => page.text("open")?,
            Some(claim) => {
                page.text("open, worked on in ")?;
                branch(page, claim)?;
            }
        }
        page.text("</p>")?;
    }
    match mine().count().saturating_sub(SHOWN) {
        0 => {}
        1 => page.text("<p>And 1 more issue about it.</p>")?,
        n => page.markup(format_args!("<p>And {n} more issues about it.</p>"))?,
    }
    page.text("<details><summary>Fix forward</summary>")?;
    let mut buf = [0; 64];
    let sent = Sent {
        generation: landing.generation,
        before,
        commit: schedule::hex(&mut buf, landing.to).map_err(|_| Error::Limit)?,
    };
    form(page, &sent, "")?;
    page.text("</details>")
}

fn form(page: &mut Page<'_, impl Reservations>, sent: &Sent<'_>, typed: &str) -> Render {
    // The first line end after the tag is not part of the text.
    page.markup(format_args!(
        "<form method=\"post\" action=\"/issue\" class=\"comment\"><input type=\"hidden\" name=\"fix\" value=\"{sent}\"><label>What should be different<textarea name=\"text\" rows=\"4\" required maxlength=\"{}\">\n",
        store::MAX_DESCRIPTION
    ))?;
    page.escape(typed.as_bytes(), true)?;
    page.text("</textarea></label><button>File an issue</button></form>")
}

/// An issue's text as it is put together.
pub(super) struct Text<'a, A> {
    pub(super) admission: &'a A,
    pub(super) out: Vec<u8>,
}

impl<A: Reservations> Text<'_, A> {
    pub(super) fn add(&mut self, parts: &[&str]) -> Result<(), Failure> {
        for part in parts {
            td_alloc::extend_from_slice_in(self.admission, &mut self.out, part.as_bytes())
                .map_err(|_| refs::Error::Allocation)?;
        }
        Ok(())
    }

    /// A list of `count` lines, which `write` adds one at a time, as far as
    /// they fit `limit`.
    fn list(
        &mut self,
        heading: &str,
        count: usize,
        limit: usize,
        mut write: impl FnMut(&mut Self, usize) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let start = self.out.len();
        self.add(&["\n\n", heading])?;
        for at in 0..count {
            let mark = self.out.len();
            self.add(&["\n- "])?;
            write(self, at)?;
            let last = at + 1 == count;
            if self.out.len() + if last { 0 } else { MORE } <= limit {
                continue;
            }
            if at == 0 {
                self.out.truncate(start);
                return Ok(());
            }
            self.out.truncate(mark);
            let mut buf = [0; MORE];
            let rest = format_into(&mut buf, format_args!("\n- and {} more", count - at))
                .map_err(|_| invalid())?;
            return self.add(&[rest]);
        }
        if count == 0 {
            self.out.truncate(start);
        }
        Ok(())
    }
}

/// The first of the owner's words that fit a title, with "…" where their
/// line goes on.
pub(super) fn title(words: &str, buf: &mut [u8; store::MAX_TITLE]) -> Result<usize, Failure> {
    const CUT: &str = "…";
    const MOST: usize = store::MAX_TITLE - CUT.len();
    fn put(buf: &mut [u8], at: usize, text: &str) -> Result<usize, Failure> {
        let end = at + text.len();
        let to = buf.get_mut(at..end).ok_or_else(invalid)?;
        to.copy_from_slice(text.as_bytes());
        Ok(end)
    }
    let line = words.trim().lines().next().unwrap_or_default();
    // Where the title ends so far, and its last word that leaves room for CUT.
    let (mut len, mut cut) = (0, 0);
    for word in line.split_whitespace() {
        let gap = if len > 0 { " " } else { "" };
        if len + gap.len() + word.len() > store::MAX_TITLE {
            if cut == 0 {
                // The first word alone leaves none.
                let first = line.split_whitespace().next().unwrap_or_default();
                cut = MOST;
                while !first.is_char_boundary(cut) {
                    cut -= 1;
                }
                put(buf, 0, first.get(..cut).ok_or_else(invalid)?)?;
            }
            return put(buf, cut, CUT);
        }
        len = put(buf, len, gap)?;
        len = put(buf, len, word)?;
        if len <= MOST {
            cut = len;
        }
    }
    Ok(len)
}

/// The issue's text: which landing it is about, the owner's words, and as
/// much as fits of what landed. Their words are never cut.
fn describe<A: Reservations>(
    admission: &A,
    landing: &Landing,
    words: &str,
    commits: &[Revision],
    raw: &[u8],
) -> Result<Vec<u8>, Failure> {
    let mut text = Text {
        admission,
        out: Vec::new(),
    };
    let mut buf = [0; 16];
    let commit =
        format_into(&mut buf, format_args!("{}", Short(landing.to))).map_err(|_| invalid())?;
    let topic = store::short(&landing.topic);
    text.add(&[LEAD, topic, COMMIT, commit, "\n\n", words.trim()])?;
    let limit = store::MAX_DESCRIPTION;
    // The paths have at least half of the room that is left.
    let half = text.out.len() + limit.saturating_sub(text.out.len()) / 2;
    text.list("Its commits on main:", commits.len(), half, |text, at| {
        let commit = commits.get(at).ok_or_else(invalid)?;
        let mut buf = [0; 16];
        let id =
            format_into(&mut buf, format_args!("{}", Short(commit.id))).map_err(|_| invalid())?;
        let message = diff::message(&commit.body).ok();
        let line = message.and_then(|m| m.lines().next());
        match diff::subject(line) {
            line if store::plain(line, false).is_ok() => text.add(&[id, " ", line.trim()]),
            _ => text.add(&[id]),
        }
    })?;
    let mut paths = Vec::new();
    diff::each_path(raw, |path| {
        td_alloc::push_in(admission, &mut paths, path).map_err(|_| refs::Error::Allocation.into())
    })?;
    text.list("Files it changed:", paths.len(), limit, |text, at| {
        let path = std::str::from_utf8(paths.get(at).ok_or_else(invalid)?);
        match path {
            Ok(path) if store::plain(path, false).is_ok() => text.add(&[path]),
            _ => text.add(&["(a name that cannot be written here)"]),
        }
    })?;
    Ok(text.out)
}

/// What a form names: its landing, and the page it is on.
struct Sent<'a> {
    generation: u64,
    before: Option<u64>,
    commit: &'a str,
}

impl<'a> Sent<'a> {
    fn parse(value: &'a str) -> Result<Self, Failure> {
        let mut parts = value.splitn(3, '.');
        let mut next = || parts.next().ok_or(Failure::Usage);
        let sent = Self {
            generation: revision_number(next()?)?,
            before: Some(previous_number(next()?)?).filter(|n| *n > 0),
            commit: next()?,
        };
        let hex = sent.commit.bytes().all(|b| b.is_ascii_hexdigit());
        (hex && sent.commit.len() <= 64)
            .then_some(sent)
            .ok_or(Failure::Usage)
    }
}

impl std::fmt::Display for Sent<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let before = self.before.unwrap_or(0);
        write!(f, "{}.{before}.{}", self.generation, self.commit)
    }
}

/// How far a form came before it failed.
#[derive(Default)]
struct Reached {
    landing: Option<Landing>,
    /// The store was asked to file the issue.
    asked: bool,
}

/// File the issue and name the entry to show.
fn file(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    sent: &Sent<'_>,
    words: &str,
    reached: &mut Reached,
) -> Result<After, Failure> {
    let started = std::time::Instant::now();
    let (objects, format, head, landing, before) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let head =
                read_head(admission, db, format, MAIN, None)?.ok_or(Failure::MissingBranch)?;
            let mut landing = None;
            let before = sent.generation.saturating_sub(1);
            db.query("landed_after", &[Arg::Value(Uint(before))], |r| {
                if number(&r, 0)? == sent.generation {
                    landing = Some(Landing::of(admission, format, &r)?);
                }
                Ok(())
            })?;
            let landing = landing.ok_or(Failure::MissingCandidate)?;
            // What landed since the page was read may have moved the entry
            // off the first page.
            let mut before = sent.before;
            if before.is_none() {
                let end = end(db)?;
                let (first, _) = rows(admission, db, format, end)?;
                let mut first = first.iter().take(PAGE);
                if !first.any(|l| l.generation == landing.generation) {
                    before = Some(landing.generation.saturating_add(1));
                }
            }
            Ok((objects, format, head, landing, before))
        })
    })?;
    // After a restore the same place in the log can be another landing's.
    if Id::from_hex(format, sent.commit) != Some(landing.to) {
        return Err(refs::Error::Stale.into());
    }
    let landing = reached.landing.get_or_insert(landing);
    let mut buf = [0; 64];
    let (mut commits, mut changes) = (Vec::new(), Vec::new());
    let read = schedule::hex(&mut buf, head.id)
        .and_then(|id| checked_tip(format, MAIN, id, &head))
        .and_then(|tip| {
            objects.inspect(admission, &head, tip, |main| {
                if !main.contains(landing.to)? || !main.contains(landing.from)? {
                    return Ok(());
                }
                // Each is whole or left out.
                let mut own = Vec::new();
                main.own(None, landing.to, Some(landing.from), &mut own)?;
                commits = own;
                let mut raw = Vec::new();
                main.diff_between(Some(landing.from), landing.to, &mut raw)?;
                changes = raw;
                Ok(())
            })
        });
    match read {
        // The first line names the landing, so that the issue does without
        // the lists while main is being indexed or if they are too long.
        Ok(()) | Err(Failure::Pack(Error::Limit | Error::Exceeds(_))) => {}
        Err(failure) => log(Some("fix forward lists"), started, &failure),
    }
    let text = describe(admission, landing, words, &commits, &changes)?;
    let text = std::str::from_utf8(&text).map_err(|_| invalid())?;
    let mut buf = [0; store::MAX_TITLE];
    let len = title(words, &mut buf)?;
    let title = buf.get(..len).ok_or_else(invalid)?;
    let title = std::str::from_utf8(title).map_err(|_| invalid())?;
    let draft = Draft::new(title, text)?;
    reached.asked = true;
    match store::file("other", &draft, store::By::person(actor)) {
        // Filed too, but for its number, which the entry finds.
        Ok(_) | Err(Failure::IssueFiled(_)) => Ok(After::Entry(before, landing.to)),
        Err(failure) => Err(failure),
    }
}

/// The page that says why nothing was filed, with what was typed still in
/// the form, and its status.
fn again(
    page: &mut Page<'_, impl Reservations>,
    actor: &str,
    sent: &Sent<'_>,
    words: &str,
    failure: &Failure,
    reached: &Reached,
) -> Result<&'static str, Failure> {
    issues::outside(page, actor)?;
    page.text(r#"<div class="row"><h1>Fix forward</h1><nav class="tools"><a href=""#)?;
    match &reached.landing {
        Some(landing) => {
            page.markup(format_args!(
                r#"{}">Back to what landed</a></nav></div><p>About "#,
                After::Entry(sent.before, landing.to)
            ))?;
            branch(page, &landing.topic)?;
            page.text(" &middot; ")?;
            short(page, landing.to)?;
            page.text("</p>")?;
        }
        None => page.text(r#"/?landed">Back to what landed</a></nav></div>"#)?,
    }
    page.text(r#"<p class="cut">"#)?;
    let status = match failure {
        _ if failure.passing().is_some() => {
            let (status, why) = for_now(failure, true).ok_or_else(invalid)?;
            page.text(why)?;
            status
        }
        Failure::Issue(refused) => {
            match refused {
                Refused::Title => page.text("Not saved: say what should be different.")?,
                Refused::Description => page.markup(format_args!(
                    "Not saved: it is too long. An issue holds {} bytes, with the line that names what landed.",
                    store::MAX_DESCRIPTION
                ))?,
                refused => page.markup(format_args!("Not saved: {refused}."))?,
            }
            match refused {
                Refused::Full | Refused::UnknownArea => "409 Conflict",
                _ => "422 Unprocessable Content",
            }
        }
        _ if reached.asked => {
            page.text(r#"It is not certain that this was saved. <a href="/?issues=open">Look at the issues</a> before you send it again."#)?;
            "500 Internal Server Error"
        }
        Failure::MissingCandidate | Failure::Refs(refs::Error::Stale) => {
            page.text(r#"Not saved: the forge's log does not have this landing. You can copy what you wrote into <a href="/?issues=new">a new issue</a>."#)?;
            "409 Conflict"
        }
        _ => {
            page.text("Not saved: the forge could not do it just now. What you wrote is still here: try again.")?;
            "503 Service Unavailable"
        }
    };
    page.text("</p>")?;
    form(page, sent, words)?;
    page.text("</main></body></html>")?;
    Ok(status)
}

/// Answer the form, whose body follows `NAME`.
pub(in super::super) fn submit(
    out: impl Write,
    path: &Path,
    actor: &str,
    body: &str,
) -> Result<(), Failure> {
    let started = std::time::Instant::now();
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut typed =
        td_alloc::filled_vec(&admission, body.len(), 0u8).map_err(|_| refs::Error::Allocation)?;
    let read = body
        .split_once("&text=")
        .ok_or(Failure::Usage)
        .and_then(|(value, raw)| {
            let words = issues::field(&mut typed.as_mut_slice(), raw)?;
            Ok((Sent::parse(value)?, words))
        });
    let Ok((sent, words)) = read else {
        return respond(out, "400 Bad Request", b"Invalid review request.");
    };
    let mut reached = Reached::default();
    let failure = match file(&admission, path, actor, &sent, words, &mut reached) {
        Ok(after) => return redirect(out, after),
        Err(failure) => failure,
    };
    if !matches!(failure, Failure::Issue(_)) {
        log(Some("fix forward form"), started, &failure);
    }
    let mut page = Page {
        admission: &admission,
        body: Vec::new(),
    };
    let status = again(&mut page, actor, &sent, words, &failure, &reached)?;
    respond(out, status, &page.body)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::tests::landing;
    use super::*;

    fn titled(words: &str) -> String {
        let mut buf = [0; store::MAX_TITLE];
        let len = title(words, &mut buf).ok().unwrap();
        String::from_utf8(buf.get(..len).unwrap().to_vec()).unwrap()
    }

    #[test]
    fn a_title_is_the_first_words_that_fit() {
        assert_eq!(titled("\n  Use\tone  list.\nThe rest."), "Use one list.");
        assert_eq!(titled(" \n "), "");
        assert_eq!(titled(&"a".repeat(120)), "a".repeat(120));
        assert_eq!(titled(&"a".repeat(121)), format!("{}…", "a".repeat(117)));
        // Not in the middle of a character, and not in that of a word.
        assert_eq!(titled(&"é".repeat(61)), format!("{}…", "é".repeat(58)));
        let words = titled(&"four ".repeat(40));
        assert_eq!(words, format!("{}four…", "four ".repeat(22)));
        // Two spaces for one do not make a line too long.
        let spaced = format!("{}{}b", "a ".repeat(30), "  ".repeat(40));
        assert_eq!(titled(&spaced), format!("{}b", "a ".repeat(30)));
        let full = format!("{} {}", "a".repeat(59), "b".repeat(60));
        assert_eq!(titled(&full), full);
        assert_eq!(titled(&full.replace(' ', "   ")), full);
        assert_eq!(titled(&format!("{full} c")), format!("{}…", "a".repeat(59)));
        assert_eq!(
            titled(&format!("{} c", "a".repeat(119))),
            format!("{}…", "a".repeat(117))
        );
        for n in 100..140 {
            assert!(titled(&format!("{} bb cc", "a".repeat(n))).len() <= store::MAX_TITLE);
        }
    }

    fn described(words: &str, commits: usize, paths: usize) -> String {
        let commit = |n: usize| Revision {
            id: Id::Sha1([0xcd; 20]),
            body: format!("author a\n\nCommit {n}\n\nMore.\n").into_bytes(),
        };
        let commits: Vec<_> = (1..=commits).map(commit).collect();
        let zero = "0".repeat(40);
        let raw: String = (1..=paths)
            .map(|n| format!(":000000 100644 {zero} {zero} A\0dir/file {n}\0"))
            .collect();
        let admission = td_alloc::Alloc::UNLIMITED;
        let text = describe(
            &admission,
            &landing(7, 0, true),
            words,
            &commits,
            raw.as_bytes(),
        );
        String::from_utf8(text.ok().unwrap()).unwrap()
    }

    #[test]
    fn a_text_names_its_landing_and_as_much_of_it_as_fits() {
        let text = described(" No.\n\nTwice. ", 1, 2);
        assert_eq!(
            text,
            "Landed PR: work/a, commit b, commit abababababab\n\nNo.\n\nTwice.\n\nIts commits on main:\n- cdcdcdcdcdcd Commit 1\n\nFiles it changed:\n- dir/file 1\n- dir/file 2"
        );
        assert_eq!(names(&text), Some(("work/a, commit b", "abababababab")));
        assert!(Short(landing(7, 0, true).to).is("abababababab"));
        assert!(!Short(landing(7, 0, true).to).is("ababababab"));
        for other in ["", "Landed PR: a", "x\nLanded PR: a, commit b"] {
            assert_eq!(names(other), None, "{other}");
        }
        assert!(!described("No.", 0, 0).contains("\n- "));
        let first = text.lines().next().unwrap().len() + 2;
        for words in (0..60).chain([1000, 3900, 3990]).chain(4020..4096 - first) {
            let words = "w".repeat(words);
            let text = described(&words, 90, 900);
            assert!(text.len() <= store::MAX_DESCRIPTION, "{}", text.len());
            assert!(text.contains(&words));
            // Every list that is cut says how much is left out.
            for list in text.split("\n\n").filter(|part| part.contains("\n- ")) {
                let last = list.lines().last().unwrap();
                assert!(last.starts_with("- and "), "{list}");
            }
        }
        let text = described("No.", 90, 900);
        assert!(text.contains("Commit 1\n") && text.contains("dir/file 1\n"));
    }
}
