//! Whether the mail server is well, and what its domains need in DNS.
use super::{
    backup, date, edits, first_address, json_text, network_time, ports, schema_step, Answer,
    Context, Options, Refusal, State,
};
use std::{
    fmt::Write as _,
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::Arc,
    time::Duration,
};
use td_crypto::{ClientConfig, ClockHandle, TlsProtocol, TlsSession, TrustStore};
use td_mta::{
    clock::{RuntimeClock, TlsClockSource},
    ids::AccountId,
    tddb::{
        desk::{Away, Visit},
        records, Announced, CopyRow, Mx, Owner, Sign,
    },
};

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
/// The services in the order in which mail passes them. Each signs once a
/// minute.
const SERVICES: &[&str] = &["receive", "web", "relay", "upkeep", "acme"];
const SILENT_MS: i64 = 5 * 60_000;
/// A start takes seconds. At most it takes two visits to the store and one
/// to the certificate authority, which are cut off within two minutes. A
/// service that waits for something says so, and starts no longer.
const START_MS: i64 = 5 * 60_000;
/// So many starts, each within ten minutes of the one before, are not an
/// update, a reboot or a changed setting.
const STARTS: u64 = 5;
const RESTLESS_MS: i64 = 10 * 60_000;
/// How long the service that copies may take to say what it does.
const DESK: Duration = Duration::from_secs(5);
/// How long a copy may stand still. The longest message takes an hour at
/// some 20 KiB a second.
const STILL_MS: i64 = HOUR_MS;

/// Connect to a listener of this machine, which may serve nobody.
fn dial(at: SocketAddr) -> io::Result<TcpStream> {
    let patience = Duration::from_secs(5);
    let socket = TcpStream::connect_timeout(&at, patience)?;
    socket.set_read_timeout(Some(patience))?;
    socket.set_write_timeout(Some(patience))?;
    Ok(socket)
}

/// Whether the listener for mail at `at` greets who comes.
fn greets(at: SocketAddr) -> bool {
    let mut greeting = [0; 4];
    let heard = || -> io::Result<()> {
        let mut socket = dial(at)?;
        socket.read_exact(&mut greeting)?;
        socket.write_all(b"QUIT\r\n")
    }();
    heard.is_ok() && greeting == *b"220 "
}

/// Whether the listener for td-mail at `at` answers TLS for `name`. The
/// kernel takes a connection even if nobody serves it.
fn negotiates(at: SocketAddr, name: &str) -> bool {
    let mut first = [0; 1];
    let heard = || -> Option<()> {
        let clock = TlsClockSource::new(Arc::new(RuntimeClock::new()));
        let config = ClientConfig::new(
            &TrustStore::public_roots().ok()?,
            Arc::new(ClockHandle::new(clock)),
            TlsProtocol::Http1,
        );
        let mut session = TlsSession::client(Arc::new(config.ok()?), name).ok()?;
        let mut socket = dial(at).ok()?;
        let mut hello = [0; 4096];
        loop {
            let length = session.drain_ciphertext(&mut hello).ok()?;
            let Some(part @ [_, ..]) = hello.get(..length) else {
                break;
            };
            socket.write_all(part).ok()?;
        }
        socket.read_exact(&mut first).ok()
    }();
    // The first byte of a handshake or an alert, which is an answer too.
    heard.is_some() && matches!(first, [0x15 | 0x16])
}

/// What the service that gave `sign` does `now`, and whether that is ill.
fn doing(sign: Option<&Sign>, now: i64) -> (&str, bool) {
    let Some(sign) = sign.filter(|sign| now.saturating_sub(sign.at) <= SILENT_MS) else {
        return ("silent", true);
    };
    let since = now.saturating_sub(sign.started_at);
    if sign.starts >= STARTS && since <= RESTLESS_MS {
        return ("restarting", true);
    }
    let ill = match sign.state.as_str() {
        "starting" => since > START_MS,
        state => matches!(state, "panicked" | "waiting-for-store" | "schema-changed"),
    };
    (&sign.state, ill)
}

/// How the copy in `row` stands `now`, and whether a person has to do
/// something. `busy` is the account that the service copies, if it said.
fn copying(row: &CopyRow, busy: Result<Option<AccountId>, Away>, now: i64) -> (&str, bool) {
    let is_at_it = match busy {
        Ok(busy) => busy == Some(row.account),
        Err(Away::Nobody) => false,
        // Then its own row says since when nothing moved.
        Err(Away::Silent) => true,
    };
    if row.running && !is_at_it {
        // The sign-in is kept nowhere, so it cannot go on by itself.
        return ("interrupted, repeat account-copy", true);
    }
    let ill = if row.running {
        now.saturating_sub(row.moved_at) > STILL_MS
    } else {
        !matches!(
            &*row.state,
            "complete" | "complete, see the report" | "stopped"
        )
    };
    (&row.state, ill)
}

/// The fields of a status line, and what of them needs a person.
struct Report {
    fields: String,
    attention: String,
}
impl Report {
    fn field(&mut self, name: &str, value: std::fmt::Arguments<'_>) {
        self.fields.push_str(&format!(",\"{name}\":{value}"));
    }
    fn attend(&mut self, bad: bool, what: &str) {
        if bad {
            let comma = if self.attention.is_empty() { "" } else { "," };
            self.attention.push_str(&format!("{comma}\"{what}\""));
        }
    }
    fn clock(&mut self, clock: &network_time::Heard, options: &Options) {
        self.field("network_time", format_args!("{}", clock.time.is_some()));
        if clock.time.is_none() {
            let last = network_time::last(&options.time);
            let last = last.map(date);
            let last = last.as_deref().unwrap_or("never");
            self.field("network_time_last_heard", format_args!("\"{last}\""));
        }
        self.attend(clock.time.is_none(), "no-network-time");
        self.attend(!clock.usable, "machine-clock");
    }
    fn answer(mut self) -> Answer {
        let well = self.attention.is_empty();
        self.fields
            .push_str(&format!(",\"attention\":[{}]", self.attention));
        Answer {
            fields: self.fields,
            well,
        }
    }
}

impl Context<'_> {
    pub(super) fn status(&self) -> Result<Answer, Refusal> {
        let mut report = Report {
            fields: String::new(),
            attention: String::new(),
        };
        let clock = network_time::look(&self.options.time);
        let mut owner = match self.owner() {
            // The store waits for the clock too, and this says why.
            Err(_) if !clock.usable => {
                report.clock(&clock, self.options);
                return Ok(report.answer());
            }
            Err(why) if why.code == "schema-changed" => {
                self.change(&mut report, why)?;
                report.clock(&clock, self.options);
                return Ok(report.answer());
            }
            owner => owner?,
        };
        let selected = owner.selected()?;
        let has = edits::has(&selected.text)?;
        report.attend(!has.smart_host, "no-smart-host");
        report.attend(!has.account, "no-account");

        let now = owner.now()?;
        let certificate = owner.certificate(&self.machine.certificate)?;
        report.attend(certificate.is_none(), "terms-not-accepted");
        if let Some(own) = certificate {
            let days = own.expires_ms.saturating_sub(now).div_euclid(DAY_MS);
            let has = own.generation > 0;
            if has {
                report.field("certificate_days", format_args!("{days}"));
            }
            report.field("certificate_failures", format_args!("{}", own.failures));
            report.attend(!has || days < 0, "no-certificate");
            // Renewal begins halfway, so by then it failed for weeks, or
            // nobody tried.
            report.attend(has && days < 14, "certificate-renewal");
        }

        let (mut policies, mut lacking, mut failed) = (String::new(), false, None);
        let whole = edits::mta_sts(&selected.text, |domain, mode| {
            let comma = if policies.is_empty() { "" } else { "," };
            let _ = write!(
                policies,
                "{comma}{{\"domain\":\"{}\",\"mode\":\"{}\"",
                json_text(domain),
                json_text(mode)
            );
            let own = self.machine.policy(self.store.budget, domain);
            let own = own.and_then(|asked| owner.certificate(&asked.certificate));
            let own = own.map_err(|error| {
                failed = Some(error);
                edits::Error::Missing
            })?;
            let (days, failures) = match own {
                Some(own) if own.generation > 0 => {
                    let left = own.expires_ms.saturating_sub(now);
                    (Some(left.div_euclid(DAY_MS)), own.failures)
                }
                own => (None, own.map_or(0, |own| own.failures)),
            };
            lacking |= days.is_none_or(|days| days < 14);
            if let Some(days) = days {
                let _ = write!(policies, ",\"certificate_days\":{days}");
            }
            let _ = write!(policies, ",\"certificate_failures\":{failures}}}");
            Ok(())
        });
        // It is the store that failed, and not the configuration.
        failed.map_or(Ok(()), Err)?;
        whole?;
        if !policies.is_empty() {
            report.field("mta_sts", format_args!("[{policies}]"));
        }
        report.attend(lacking, "mta-sts");

        // Nobody else hands in an account during the visit, so what the desk
        // says and the rows are of one time.
        let desk = Visit::new(&self.options.desk, DESK);
        let rows = owner.copies()?;
        let busy = desk.map(|visit| visit.busy());
        self.services(&mut owner, now, busy.err(), &mut report)?;
        let (mut copies, mut ill) = (String::new(), false);
        for row in &rows {
            let address =
                first_address(&selected.text, row.account, json_text)?.unwrap_or_default();
            let (state, unwell) = copying(row, busy, now);
            ill |= unwell;
            let comma = if copies.is_empty() { "" } else { "," };
            let _ = write!(
                copies,
                "{comma}{{\"address\":\"{address}\",\"state\":\"{}\",\"messages_there\":{},\
                 \"messages_here\":{},\"not_copied\":{},\"started\":\"{}\",\"moved\":\"{}\",\"only_new\":{}}}",
                json_text(state),
                row.there,
                row.here,
                row.failed,
                date(row.started_at),
                date(row.moved_at),
                row.only_new
            );
        }
        if !copies.is_empty() {
            report.field("copies", format_args!("[{copies}]"));
        }
        report.attend(ill, "account-copy");

        let queue = owner.queue()?;
        if let Some(oldest) = queue.oldest_ms {
            report.field("oldest_unsent_minutes", format_args!("{}", oldest / 60_000));
            report.attend(oldest > 4 * HOUR_MS, "unsent-mail");
        }
        report.field("held_routes", format_args!("{}", queue.held));
        report.attend(queue.held > 0, "route-repair");

        // One that is full takes no mail.
        let space = backup::space(self.options)?;
        if let Some(full) = owner.fullest(&selected, &self.machine, space.most)? {
            let address =
                first_address(&selected.text, full.account, json_text)?.unwrap_or_default();
            report.field("fullest_account", format_args!("\"{address}\""));
            report.field("fullest_account_percent", format_args!("{}", full.percent));
            report.attend(full.percent >= 80, "account-nearly-full");
        }

        // Without it mail is still sent, but nothing is given up.
        report.clock(&clock, self.options);
        // The store's clock never goes back. After it ran ahead it stands
        // still, and so does every wait for a next attempt.
        let clock = clock.time.unwrap_or_else(network_time::machine);
        report.attend(network_time::ahead(now, clock), "store-clock-ahead");

        report.field("store_bytes", format_args!("{}", space.used));
        report.field("store_most_bytes", format_args!("{}", space.most));
        report.field("disk_free_bytes", format_args!("{}", space.free));
        let full = space.used > space.most / 5 * 4 || !space.fits_backup();
        report.attend(full, "store-nearly-full");

        let backup = backup::last(self.options);
        if let Some(at) = backup {
            report.field("last_backup", format_args!("\"{}\"", date(at)));
        }
        // A mark from a time to come says nothing.
        let late = backup.is_none_or(|at| {
            clock.saturating_sub(at) > 36 * HOUR_MS || network_time::ahead(at, clock)
        });
        report.attend(late, "backup");

        Ok(report.answer())
    }

    /// How far the store is on its way to the version of this system, whose
    /// services wait for it.
    fn change(&self, report: &mut Report, why: Refusal) -> Result<(), Refusal> {
        let (database, version) = self.database(&self.options.run);
        let place = schema_step::look(database, version)?;
        if place.state == State::Same {
            return Err(why);
        }
        if place.stuck() {
            return Err(place.into());
        }
        let state = match place.state {
            State::Before if !schema_step::system_is_well(&self.options.health) => {
                "waiting-for-system"
            }
            state => state.name(),
        };
        report.field("store_version", format_args!("{}", place.store));
        report.field("system_version", format_args!("{}", place.program));
        report.field("store_change", format_args!("\"{state}\""));
        report.field("store_change_rows", format_args!("{}", place.rows));
        report.field("store_change_rows_most", format_args!("{}", place.most));
        Ok(())
    }

    /// What the services said last, and whether the two that answer the
    /// network do.
    fn services(
        &self,
        owner: &mut Owner<'_>,
        now: i64,
        desk: Option<Away>,
        report: &mut Report,
    ) -> Result<(), Refusal> {
        let signs = owner.signs()?;
        let host = self.machine.acme.names.first().map_or("", String::as_str);
        let (mut ill, mut refused) = (false, false);
        let mut fields = String::new();
        for name in SERVICES {
            let sign = signs.iter().find(|sign| sign.service == *name);
            let (state, unwell) = doing(sign, now);
            let deaf = state == "ready"
                && match *name {
                    "receive" => !greets(self.options.smtp),
                    "web" => !negotiates(self.options.https, host),
                    _ => false,
                };
            let state = if deaf { "unreachable" } else { state };
            ill |= unwell || deaf;
            refused |= state == "configuration-refused";
            let comma = if fields.is_empty() { "" } else { "," };
            let _ = write!(fields, "{comma}\"{name}\":\"{}\"", json_text(state));
        }
        let copy = match desk {
            None => "ready",
            Some(Away::Nobody) => "unreachable",
            Some(Away::Silent) => "no-answer",
        };
        report.field("services", format_args!("{{{fields},\"copy\":\"{copy}\"}}"));
        report.attend(ill || desk == Some(Away::Nobody), "services");
        report.attend(refused, "configuration-refused");
        Ok(())
    }

    /// The records that the domains need, and whether DNS has them.
    pub(super) fn dns(&self) -> Result<Answer, Refusal> {
        let host = self.machine.acme.names.first();
        let host = host.ok_or(ports::Error::Corrupt)?;
        let mut owner = self.owner()?;
        let text = owner.selected()?.text;
        let policies = owner.policies(&text, &self.machine)?;
        drop(owner);
        let mut domains = Vec::new();
        edits::domains(&text, |domain| domains.push(domain.to_owned()))?;
        let time = Duration::from_secs(20);
        let found = records(&self.machine, host, &domains, &policies, time)?;
        let mut well = !found.addresses.is_empty();
        let addresses = |all: &[std::net::IpAddr]| {
            let mut text = String::new();
            for address in all {
                let comma = if text.is_empty() { "" } else { "," };
                let _ = write!(text, "{comma}\"{address}\"");
            }
            text
        };
        let mut fields = format!(
            ",\"records\":[{{\"name\":\"{host}\",\"type\":\"A\",\
             \"value\":\"the public address of this server\",\"found\":[{}]}}",
            addresses(&found.addresses)
        );
        for (domain, mx) in domains.iter().zip(&found.domains) {
            let state = match mx {
                Mx::Here => "true",
                Mx::Elsewhere => "\"another server\"",
                Mx::None => "false",
            };
            well &= *mx == Mx::Here;
            fields.push_str(&format!(
                ",{{\"name\":\"{}\",\"type\":\"MX\",\"value\":\"10 {host}.\",\"found\":{state}}}",
                json_text(domain)
            ));
        }
        for (policy, (there, announced)) in policies.iter().zip(&found.policies) {
            let state = match announced {
                Announced::This => "true",
                Announced::Another => "\"another policy\"",
                Announced::None => "false",
            };
            let here = |address| found.addresses.contains(address);
            well &= *announced == Announced::This && !there.is_empty() && there.iter().all(here);
            let domain = json_text(&policy.domain);
            let _ = write!(
                fields,
                ",{{\"name\":\"mta-sts.{domain}\",\"type\":\"A\",\
                 \"value\":\"the public address of this server\",\"found\":[{}]}}\
                 ,{{\"name\":\"_mta-sts.{domain}\",\"type\":\"TXT\",\
                 \"value\":\"v=STSv1; id={};\",\"found\":{state}}}",
                addresses(there),
                policy.id
            );
        }
        fields.push(']');
        Ok(Answer { fields, well })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const MINUTE: i64 = 60_000;

    #[test]
    fn a_listener_that_serves_nobody_holds_status_for_seconds_only() {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut socket = dial(listener.local_addr().unwrap()).unwrap();
        for limit in [socket.read_timeout(), socket.write_timeout()] {
            assert_eq!(limit.unwrap(), Some(Duration::from_secs(5)));
        }
        // More than the kernel takes for somebody who never reads.
        let begun = std::time::Instant::now();
        let refused = socket.write_all(&vec![0; 64 << 20]).unwrap_err();
        assert!(begun.elapsed() >= Duration::from_secs(4), "{refused}");
    }

    fn sign(state: &str, started_at: i64, starts: u64) -> Sign {
        Sign {
            service: "relay".into(),
            state: state.into(),
            at: 0,
            started_at,
            starts,
        }
    }

    #[test]
    fn a_service_that_does_not_get_past_its_start_is_ill() {
        // It says every minute that it still starts.
        for (minutes, ill) in [(0, false), (2, false), (5, false), (6, true), (600, true)] {
            let sign = sign("starting", -minutes * MINUTE, 1);
            assert_eq!(doing(Some(&sign), 0), ("starting", ill), "{minutes}");
        }
        // An empty store is waited for as long as it takes, and so is work.
        for state in ["waiting-for-setup", "waiting-for-certificate", "ready"] {
            let sign = sign(state, -600 * MINUTE, 1);
            assert_eq!(doing(Some(&sign), 0), (state, false));
        }
        for state in ["waiting-for-store", "schema-changed"] {
            assert_eq!(doing(Some(&sign(state, 0, 1)), 0), (state, true));
        }
    }

    #[test]
    fn a_service_that_starts_again_and_again_is_ill() {
        // Whatever it says in between.
        for state in ["starting", "ready"] {
            for (starts, minutes, expected) in [
                (4, 0, (state, false)),
                (5, 0, ("restarting", true)),
                (5, 5, ("restarting", true)),
                (5, 10, ("restarting", true)),
            ] {
                let sign = sign(state, -minutes * MINUTE, starts);
                assert_eq!(doing(Some(&sign), 0), expected, "{starts} {minutes}");
            }
        }
        // It has gone on for long enough since.
        assert_eq!(
            doing(Some(&sign("ready", -11 * MINUTE, 5)), 0),
            ("ready", false)
        );
    }

    #[test]
    fn a_copy_needs_somebody_when_it_does_not_go_on_by_itself() {
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        let text = |text| td_alloc::BudgetString::copy(&budget, text).unwrap();
        let account = AccountId::from_bytes([1; 16]);
        let other = AccountId::from_bytes([2; 16]);
        let row = |state, running| CopyRow {
            account,
            source: text("https://old.test/"),
            login: text("me"),
            only_new: false,
            run: 1,
            running,
            state: text(state),
            there: 0,
            here: 0,
            failed: 0,
            trashed: 0,
            started_at: 0,
            moved_at: 0,
        };
        let lost = ("interrupted, repeat account-copy", true);
        for (busy, minutes, expected) in [
            (Ok(Some(account)), 0, ("copying", false)),
            (Ok(Some(account)), 60, ("copying", false)),
            (Ok(Some(account)), 61, ("copying", true)),
            (Ok(Some(other)), 0, lost),
            (Ok(None), 0, lost),
            (Err(Away::Nobody), 0, lost),
            // Another command may be at the desk.
            (Err(Away::Silent), 0, ("copying", false)),
            (Err(Away::Silent), 61, ("copying", true)),
        ] {
            let row = row("copying", true);
            assert_eq!(copying(&row, busy, minutes * MINUTE), expected);
        }
        for (state, ill) in [
            ("complete", false),
            ("complete, see the report", false),
            ("stopped", false),
            ("not complete, see the report", true),
            ("sign-in refused", true),
            // It never says that.
            ("completed", true),
        ] {
            let row = row(state, false);
            assert_eq!(copying(&row, Ok(None), 90 * MINUTE), (state, ill));
        }
    }

    #[test]
    fn a_service_that_says_nothing_is_ill() {
        let sign = sign("ready", 0, 1);
        assert_eq!(doing(Some(&sign), 5 * MINUTE), ("ready", false));
        assert_eq!(doing(Some(&sign), 5 * MINUTE + 1), ("silent", true));
        assert_eq!(doing(None, 0), ("silent", true));
    }
}
