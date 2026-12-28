//! Whether the mail server is well, and what its domains need in DNS.
use super::{backup, date, edits, json_text, network_time, ports, Answer, Context, Refusal};
use std::{
    fmt::Write as _,
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};
use td_mta::tddb::{records, Mx, Owner};

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
/// The services in the order in which mail passes them. Each signs once a
/// minute.
const SERVICES: &[&str] = &["receive", "web", "relay", "upkeep", "acme"];
const SILENT_MS: i64 = 5 * 60_000;
/// Room on the disk that nothing should need.
const SPARE: u64 = 1 << 30;

/// Whether the listener for mail at `at` greets who comes.
fn greets(at: SocketAddr) -> bool {
    let mut greeting = [0; 4];
    let heard = || -> io::Result<()> {
        let mut socket = TcpStream::connect_timeout(&at, Duration::from_secs(5))?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        socket.read_exact(&mut greeting)?;
        socket.write_all(b"QUIT\r\n")
    }();
    heard.is_ok() && greeting == *b"220 "
}

/// Whether the listener for td-mail at `at` waits for what comes: one that
/// serves nobody ends the connection at once.
fn waits(at: SocketAddr) -> bool {
    let ended = || -> io::Result<usize> {
        let mut socket = TcpStream::connect_timeout(&at, Duration::from_secs(5))?;
        socket.set_read_timeout(Some(Duration::from_secs(1)))?;
        socket.read(&mut [0])
    }();
    matches!(ended, Err(error) if matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ))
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
}

impl Context<'_> {
    pub(super) fn status(&self) -> Result<Answer, Refusal> {
        let mut report = Report {
            fields: String::new(),
            attention: String::new(),
        };
        let mut owner = self.owner()?;
        let has = edits::has(&owner.selected()?.text)?;
        report.attend(!has.smart_host, "no-smart-host");
        report.attend(!has.account, "no-account");

        let now = owner.now()?;
        let certificate = owner.certificate(&self.machine)?;
        report.attend(certificate.is_none(), "terms-not-accepted");
        if let Some(own) = certificate {
            let days = (own.expires_ms - now).div_euclid(DAY_MS);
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

        self.services(&mut owner, now, &mut report)?;

        let queue = owner.queue()?;
        if let Some(oldest) = queue.oldest_ms {
            report.field("oldest_unsent_minutes", format_args!("{}", oldest / 60_000));
            report.attend(oldest > 4 * HOUR_MS, "unsent-mail");
        }
        report.field("held_routes", format_args!("{}", queue.held));
        report.attend(queue.held > 0, "route-repair");

        // Without it mail is still sent, but nothing is given up or removed.
        let network_time::Heard {
            time: heard,
            usable,
        } = network_time::look(&self.options.time);
        report.field("network_time", format_args!("{}", heard.is_some()));
        report.attend(heard.is_none(), "no-network-time");
        report.attend(!usable, "machine-clock");
        // The store's clock never goes back. After it ran ahead it stands
        // still, and so does every wait for a next attempt.
        let clock = heard.unwrap_or_else(network_time::machine);
        report.attend(network_time::ahead(now, clock), "store-clock-ahead");

        let space = backup::space(self.options)?;
        report.field("store_bytes", format_args!("{}", space.used));
        report.field("store_most_bytes", format_args!("{}", space.most));
        report.field("disk_free_bytes", format_args!("{}", space.free));
        // A backup is first written whole to the same disk.
        let full = space.used > space.most / 5 * 4 || space.free < space.used + SPARE;
        report.attend(full, "store-nearly-full");

        let backup = backup::last(self.options);
        if let Some(at) = backup {
            report.field("last_backup", format_args!("\"{}\"", date(at)));
        }
        // A mark from a time to come says nothing.
        let late =
            backup.is_none_or(|at| clock - at > 36 * HOUR_MS || network_time::ahead(at, clock));
        report.attend(late, "backup");

        let well = report.attention.is_empty();
        let mut fields = report.fields;
        fields.push_str(&format!(",\"attention\":[{}]", report.attention));
        Ok(Answer { fields, well })
    }

    /// What the services said last, and whether the two that answer the
    /// network do.
    fn services(
        &self,
        owner: &mut Owner<'_>,
        now: i64,
        report: &mut Report,
    ) -> Result<(), Refusal> {
        let signs = owner.signs()?;
        let (mut ill, mut refused) = (false, false);
        let mut fields = String::new();
        for name in SERVICES {
            let sign = signs.iter().find(|sign| sign.service == *name);
            let state = match sign {
                Some(sign) if now - sign.at <= SILENT_MS => sign.state.as_str(),
                _ => "silent",
            };
            let deaf = state == "ready"
                && match *name {
                    "receive" => !greets(self.options.smtp),
                    "web" => !waits(self.options.https),
                    _ => false,
                };
            let state = if deaf { "unreachable" } else { state };
            ill |= matches!(
                state,
                "silent" | "unreachable" | "panicked" | "waiting-for-store" | "schema-changed"
            );
            refused |= state == "configuration-refused";
            let comma = if fields.is_empty() { "" } else { "," };
            let _ = write!(fields, "{comma}\"{name}\":\"{}\"", json_text(state));
        }
        report.field("services", format_args!("{{{fields}}}"));
        report.attend(ill, "services");
        report.attend(refused, "configuration-refused");
        Ok(())
    }

    /// The records that the domains need, and whether DNS has them.
    pub(super) fn dns(&self) -> Result<Answer, Refusal> {
        let host = self.machine.acme.names.first();
        let host = host.ok_or(ports::Error::Corrupt)?;
        let text = self.owner()?.selected()?.text;
        let mut domains = Vec::new();
        edits::domains(&text, |domain| domains.push(domain.to_owned()))?;
        let found = records(&self.machine, host, &domains, Duration::from_secs(20))?;
        let mut well = !found.addresses.is_empty();
        let mut addresses = String::new();
        for address in &found.addresses {
            let comma = if addresses.is_empty() { "" } else { "," };
            let _ = write!(addresses, "{comma}\"{address}\"");
        }
        let mut fields = format!(
            ",\"records\":[{{\"name\":\"{host}\",\"type\":\"A\",\
             \"value\":\"the public address of this server\",\"found\":[{addresses}]}}"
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
        fields.push(']');
        Ok(Answer { fields, well })
    }
}
