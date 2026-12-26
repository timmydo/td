//! Whether the mail server is well, and what its domains need in DNS.
use super::{backup, date, edits, json_text, network_time, ports, Answer, Context, Refusal};
use std::time::{Duration, SystemTime};
use td_mta::tddb::{records, Mx};

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
const CLOCK_MS: i64 = 5 * 60_000;

/// This machine's own time.
fn machine_ms() -> i64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.map_or(0, |now| i64::try_from(now.as_millis()).unwrap_or(i64::MAX))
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
            // Renewal begins halfway, so by then it failed for weeks.
            report.attend(has && own.failures > 0 && days < 14, "certificate-renewal");
        }

        let queue = owner.queue()?;
        if let Some(oldest) = queue.oldest_ms {
            report.field("oldest_unsent_minutes", format_args!("{}", oldest / 60_000));
            report.attend(oldest > 4 * HOUR_MS, "unsent-mail");
        }
        report.field("held_routes", format_args!("{}", queue.held));
        report.attend(queue.held > 0, "route-repair");

        // Without it mail is still sent, but nothing is given up or removed.
        let heard = network_time::read();
        report.field("network_time", format_args!("{}", heard.is_some()));
        report.attend(heard.is_none(), "no-network-time");
        // The store's clock never goes back. After it ran ahead it stands
        // still, and so does every wait for a next attempt.
        let ahead = now.saturating_sub(heard.unwrap_or(machine_ms()));
        report.attend(ahead > CLOCK_MS, "store-clock-ahead");

        let [used, most] = backup::space(self.options)?;
        report.field("store_bytes", format_args!("{used}"));
        report.field("store_most_bytes", format_args!("{most}"));
        report.attend(used > most / 5 * 4, "store-nearly-full");

        let backup = backup::last(self.options);
        if let Some(at) = backup {
            report.field("last_backup", format_args!("\"{}\"", date(at)));
        }
        let late = backup.is_none_or(|at| now - at > 36 * HOUR_MS);
        report.attend(late, "backup");

        let well = report.attention.is_empty();
        let mut fields = report.fields;
        fields.push_str(&format!(",\"attention\":[{}]", report.attention));
        Ok(Answer { fields, well })
    }

    /// The records that the domains need, and whether DNS has them.
    pub(super) fn dns(&self) -> Result<Answer, Refusal> {
        let host = self.machine.acme.names.first();
        let host = host.ok_or(ports::Error::Corrupt)?;
        let text = self.owner()?.selected()?.text;
        let mut domains = Vec::new();
        edits::domains(&text, |domain| domains.push(domain.to_owned()))?;
        let found = records(&self.machine, host, &domains, Duration::from_secs(20))?;
        let mut well = found.address;
        let mut fields = format!(
            ",\"records\":[{{\"name\":\"{host}\",\"type\":\"A\",\
             \"value\":\"the address of this server\",\"found\":{}}}",
            found.address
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
