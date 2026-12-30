//! The commands that copy an account from another server (SERVER.md,
//! "Moving an account in").
use super::{first_address, input, json_text, Answer, Context, Refusal};
use std::{
    io::{self, Write},
    time::Duration,
};
use td_mta::tddb::{
    desk::{possible, Away, Handed, Visit},
    Owner, Trash,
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
    /// The source is the one of before at another address.
    is_moved: bool,
    /// So many messages may go to the Trash here, as they were deleted there.
    agreed: u64,
}

impl Way {
    /// What `words` behind the sign-in say.
    pub(super) fn read(words: &str) -> Option<Self> {
        let mut way = Self::default();
        let mut words = words.split_ascii_whitespace();
        while let Some(word) = words.next() {
            match word {
                "--new-address" => way.is_moved = true,
                "--trash" => way.agreed = words.next()?.parse().ok()?,
                _ => return None,
            }
        }
        Some(way)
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
        if row.is_some_and(|row| row.only_new) {
            return Err(Refusal::new(
                "copy",
                "switched",
                "the account has moved here, and a copy would undo what was done here since",
            ));
        }
        let Some(opened) = owner.open_copy(account, session, login, way.is_moved)? else {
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
            run: opened.run,
            space,
            trash: Trash {
                // The run before this one adds nothing to it any more.
                before: opened.trashed,
                agreed: way.agreed,
            },
            session,
            login,
            password,
        };
        visit.copy(&handed).map_err(|_| {
            let help = "the service that copies did not take it: repeat this command";
            Refusal::new("copy", "not-started", help)
        })?;
        Ok(format!(",\"account\":\"{account}\",\"copy\":\"started\"").into())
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
        let way = |is_moved, agreed| Some(Way { is_moved, agreed });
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
            (" 40", None),
            (" --delete 40", None),
        ] {
            assert_eq!(Way::read(words), read, "{words}");
        }
    }
}
