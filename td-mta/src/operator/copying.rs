//! The commands that copy an account from another server (SERVER.md,
//! "Moving an account in").
use super::{first_address, input, json_text, ports, Answer, Context, Refusal};
use std::{io::Write, time::Duration};
use td_mta::tddb::{
    desk::{possible, Handed, Visit},
    Owner,
};

/// How long the service may take to see to whoever comes to its desk.
const PATIENCE: Duration = Duration::from_secs(20);
/// The longest password. The sign-in there limits it further.
const PASSWORD: u64 = 3 << 10;

fn unreachable(_: ports::Error) -> Refusal {
    let help = "the service that copies does not answer, and nothing was changed: try again in \
                a minute, and look into /var/log/svc/mta-copy.log if it stays so";
    Refusal::new("copy", "unreachable", help)
}

impl Context<'_> {
    /// Copy what is not here yet of an account there. The service goes on
    /// with it after this command.
    pub(super) fn copy(
        &self,
        address: &str,
        session: &str,
        login: &str,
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
        if let Some(other) = open.or(visit.busy()).filter(|other| *other != account) {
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
        if let Some(row) = rows.iter().find(|row| row.account == account) {
            if &*row.source != session {
                let help = format!(
                    "it was copied from {} before, and one account is copied from one place",
                    &*row.source
                );
                return Err(Refusal::new("copy", "another-source", help));
            }
            if row.only_new {
                return Err(Refusal::new(
                    "copy",
                    "switched",
                    "the account has moved here, and a copy would undo what was done here since",
                ));
            }
        }
        let run = owner.open_copy(account, session, login)?;
        let handed = Handed {
            account,
            epoch: owner.epoch,
            run,
            space,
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
        let heard = Visit::new(&self.options.desk, PATIENCE).and_then(|visit| visit.stop(account));
        Ok(format!(
            ",\"account\":\"{account}\",\"copy\":\"stopped\",\"service_told\":{}",
            heard.is_ok()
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
            let help = format!(
                "no run has come to its end yet: {}. Status shows how far it is",
                json_text(state)
            );
            return Err(Refusal::new("copy", "no-report", help));
        };
        if report.split(|byte| *byte == b'\n').next() != Some(state.as_bytes()) {
            writeln!(
                out,
                "The last run has not come to its end: {state}. The one before it said:\n"
            )?;
        }
        out.write_all(&report)?;
        out.flush()?;
        Ok(())
    }
}

fn never() -> Refusal {
    Refusal::new("copy", "missing", "the account was never copied")
}
