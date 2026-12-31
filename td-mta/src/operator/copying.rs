//! The commands that copy an account from another server (SERVER.md,
//! "Moving an account in").
use super::{first_address, input, json_text, Answer, Context, Refusal};
use std::{
    io::{self, Write},
    time::Duration,
};
use td_mta::tddb::{
    desk::{possible, Away, Handed, Visit},
    CopyRow, Owner, Terms, Whole,
};

/// How long the service may take to see to whoever comes to its desk.
const PATIENCE: Duration = Duration::from_secs(20);
/// The longest password. The sign-in there limits it further.
const PASSWORD: u64 = 3 << 10;

/// Give out `text`, and nothing in it that a terminal would obey: whoever took
/// the service over could have put that there.
fn write_plain(out: &mut dyn Write, text: &[u8]) -> io::Result<()> {
    const ODD: &[u8] = "\u{fffd}".as_bytes();
    for part in text.utf8_chunks() {
        let plain = part.valid();
        let plain = plain.split(|one: char| one != '\n' && one.is_control());
        for (at, plain) in plain.enumerate() {
            if at > 0 {
                out.write_all(ODD)?;
            }
            out.write_all(plain.as_bytes())?;
        }
        if !part.invalid().is_empty() {
            out.write_all(ODD)?;
        }
    }
    Ok(())
}

fn unreachable(_: Away) -> Refusal {
    let help = "the service that copies does not answer, and nothing was changed: try again in \
                a minute, and look into /var/log/svc/mta-copy.log if it stays so";
    Refusal::new("copy", "unreachable", help)
}

/// How an account is to be copied.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Way {
    terms: Terms,
    /// Only what is new comes from now on, although so many messages were not
    /// copied.
    without: Option<u64>,
}

impl Way {
    /// What `words` behind the sign-in say.
    pub(super) fn read(words: &str) -> Option<Self> {
        let mut terms = Terms::default();
        let (mut trash, mut without) = (None, None);
        let mut words = words.split_ascii_whitespace();
        while let Some(word) = words.next() {
            match word {
                "--new-address" => terms.is_moved = true,
                "--trash" => trash = Some(words.next()?.parse().ok()?),
                "--only-new" => terms.only_new = true,
                "--without" => without = Some(words.next()?.parse().ok()?),
                "--back-to-copying" => terms.back = true,
                _ => return None,
            }
        }
        let fits = match terms.only_new {
            true => !terms.back && trash.is_none(),
            false => without.is_none(),
        };
        terms.agreed = trash.unwrap_or(0);
        fits.then_some(Self { terms, without })
    }

    /// Whether an account whose copy stands as `row` says may go this way,
    /// and what the owner has to know of it.
    fn allowed(self, row: Option<&CopyRow>) -> Result<Option<&'static str>, Refusal> {
        let refused = |code, help: String| Err(Refusal::new("copy", code, help));
        let switched = row.is_some_and(|row| row.only_new);
        let Terms { only_new, back, .. } = self.terms;
        if switched && !only_new && !back {
            return refused(
                "switched",
                "the account has moved here, and only what is new there comes with --only-new. A \
                 copy would take over what was changed and deleted there since. If that is \
                 meant, repeat this with --back-to-copying"
                    .into(),
            );
        }
        if !only_new || switched {
            return Ok(None);
        }
        match row.map(CopyRow::whole) {
            None => refused("never", "copy the account first, without --only-new".into()),
            Some(Whole::Unknown) => refused(
                "not-ended",
                "the last copy has not come to its end, and status says why: let one do so \
                 first, without --only-new"
                    .into(),
            ),
            Some(Whole::Yes) => Ok(None),
            Some(Whole::Named) => Ok(Some(
                "account-copy-report names what is not the same here as there: it stays as it is",
            )),
            Some(Whole::Not(failed)) if self.without == Some(failed) => Ok(None),
            Some(Whole::Not(failed)) => refused(
                "not-complete",
                format!(
                    "{failed} messages there are known not to be here, and account-copy-report \
                     says which, and what else is not known. Later runs try them again. To go \
                     on all the same, repeat this with --without {failed}"
                ),
            ),
        }
    }
}

impl Context<'_> {
    /// Copy what is not here yet of an account there. The service goes on
    /// with it after this command.
    pub(super) fn copy(
        &self,
        address: &str,
        session: &str,
        login: &str,
        way: Way,
    ) -> Result<Answer, Refusal> {
        let input = input(PASSWORD)?;
        let password = std::str::from_utf8(&input).unwrap_or_default();
        let password = password.strip_suffix('\n').unwrap_or(password);
        let password = password.strip_suffix('\r').unwrap_or(password);
        let (is_one, signs_in) = possible(self.store.budget, session, login, password)?;
        if !is_one {
            return Err(Refusal::new(
                "arguments",
                "address",
                "the other server's is https://HOST/.well-known/jmap",
            ));
        }
        if !signs_in {
            return Err(Refusal::new(
                "input",
                "secret",
                "the password there is one line on the standard input, and neither it nor the \
                 user may be empty or have a control character, nor the user a colon",
            ));
        }
        let space = super::backup::space(self.options)?.grows();
        // Until this visit is over nobody else hands in an account.
        let visit = Visit::new(&self.options.desk, PATIENCE).map_err(unreachable)?;
        let (_lock, mut owner) = self.changing()?;
        let account = self.known(&mut owner, address)?;
        let rows = owner.copies()?;
        // One that was interrupted is open too, and nobody is busy with it.
        let open = rows.iter().find(|row| row.running).map(|row| row.account);
        if let Some(other) = open.filter(|other| *other != account) {
            let help = |other: &str| {
                format!(
                    "the copy of {other} is open, and only one is at a time: status shows how \
                     far it is, account-copy {other} goes on with one that was interrupted, and \
                     account-copy-stop {other} ends it"
                )
            };
            let named = first_address(&owner.selected()?.text, other, help)?;
            let help = named.unwrap_or_else(|| help("another account"));
            return Err(Refusal::new("copy", "busy", help));
        }
        if visit.busy().is_some_and(|other| other != account) {
            let help = "the copy of another account was stopped and is about to end: try again \
                        in a minute, and restart the machine if it stays so";
            return Err(Refusal::new("copy", "busy", help));
        }
        let row = rows.iter().find(|row| row.account == account);
        let known = way.allowed(row)?;
        let Some(run) = owner.open_copy(account, session, login, way.terms)? else {
            let help = format!(
                "mail was copied from {} before, and that of another server would come beside \
                 it. If it is the same server at a new address, add --new-address",
                row.map_or("another server", |row| &*row.source)
            );
            return Err(Refusal::new("copy", "another-source", help));
        };
        let handed = Handed {
            account,
            epoch: owner.epoch,
            run,
            space,
            only_new: way.terms.only_new,
            session,
            login,
            password,
        };
        visit.copy(&handed).map_err(|_| {
            let help = "the service that copies did not take it: repeat this command";
            Refusal::new("copy", "not-started", help)
        })?;
        let (field, known, end) = known.map_or(("", "", ""), |known| (",\"know\":\"", known, "\""));
        Ok(format!(",\"account\":\"{account}\",\"copy\":\"started\"{field}{known}{end}").into())
    }

    /// End the copy of an account. What is here stays.
    pub(super) fn stop_copy(&self, address: &str) -> Result<Answer, Refusal> {
        let (_lock, mut owner) = self.changing()?;
        let account = self.known(&mut owner, address)?;
        if owner.copied(account)?.is_none() {
            return Err(never());
        }
        // From here on it writes nothing, whether or not it hears of it.
        owner.close_copy(account)?;
        // One that came to its end before stays as it is. This is read before
        // the visit, which may take longer than the store is there for.
        let row = owner.copied(account)?.ok_or_else(never)?;
        let told =
            Visit::new(&self.options.desk, PATIENCE).is_ok_and(|visit| visit.stop(account).is_ok());
        Ok(format!(
            ",\"account\":\"{account}\",\"copy\":\"{}\",\"service_told\":{}",
            json_text(&row.state),
            told
        )
        .into())
    }

    /// Give out what the last run found that came to its end, for people.
    pub(super) fn copy_report(&self, address: &str, out: &mut dyn Write) -> Result<(), Refusal> {
        let mut owner: Owner<'_> = self.owner()?;
        let account = self.known(&mut owner, address)?;
        let row = owner.copied(account)?.ok_or_else(never)?;
        let state = &*row.state;
        let Some(report) = owner.copy_report(account)? else {
            let help =
                format!("no run has come to its end yet: {state}. Status shows how far it is");
            return Err(Refusal::new("copy", "no-report", help));
        };
        if report.split(|byte| *byte == b'\n').next() != Some(state.as_bytes()) {
            writeln!(
                out,
                "The copy is at this now: {}. The last run that came to its end said:\n",
                json_text(state)
            )?;
        }
        write_plain(out, &report)?;
        out.flush()?;
        Ok(())
    }
}

fn never() -> Refusal {
    Refusal::new("copy", "missing", "the account was never copied")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_of_a_copy_are_read_whole_or_not_at_all() {
        let plain = Terms::default();
        let so = |terms, without| Some(Way { terms, without });
        let way = |is_moved, agreed| {
            let terms = Terms {
                is_moved,
                agreed,
                ..plain
            };
            so(terms, None)
        };
        let moved = |is_moved, without| {
            let terms = Terms {
                is_moved,
                only_new: true,
                ..plain
            };
            so(terms, without)
        };
        let back = |agreed| {
            let terms = Terms {
                agreed,
                back: true,
                ..plain
            };
            so(terms, None)
        };
        for (words, read) in [
            ("", way(false, 0)),
            (" --new-address", way(true, 0)),
            (" --trash 40", way(false, 40)),
            (" --trash 40 --new-address", way(true, 40)),
            (" --new-address --trash 0", way(true, 0)),
            (" --trash", None),
            (" --trash all", None),
            (" --trash -1", None),
            (" --trash 1 2", None),
            (" --trash --new-address", None),
            (" --only-new", moved(false, None)),
            (" --only-new --without 0", moved(false, Some(0))),
            (
                " --without 7 --new-address --only-new",
                moved(true, Some(7)),
            ),
            (" --back-to-copying", back(0)),
            (" --back-to-copying --trash 4", back(4)),
            (" --without 7", None),
            (" --only-new --without", None),
            (" --only-new --trash 4", None),
            (" --only-new --trash 0", None),
            (" --only-new --back-to-copying", None),
            (" --back-to-copying --without 1", None),
            (" 40", None),
            (" --delete 40", None),
        ] {
            assert_eq!(Way::read(words), read, "{words}");
        }
    }
}
