//! DKIM and DMARC share a worker, DNS meter and borrow of the admitted DATA.
use super::{Cell, Control, Owner, Phase, Receiving, Slot};
use crate::{
    clock::RuntimeClock,
    dkim, dmarc,
    ports::{Clock, Deadline},
    smtp_storage::{Job, Storage},
    spf::{Dns, DnsError, Query, Record},
    spf_dns::Resolver,
};
use std::{
    net::SocketAddr,
    sync::atomic::{AtomicBool, Ordering},
    thread,
};

pub(crate) const STACK_BYTES: usize = 1024 * 1024;
/// One message's DKIM and DMARC budget, from the moment a worker takes it.
const BUDGET_MS: u64 = 2_000;
/// DKIM's part of what is left. Signing domains that answer slowly must
/// leave time to find the author's policy.
const fn dkim_part(remaining: u64) -> u64 {
    remaining / 2
}
/// A peer holds at most `SMTP_DATA_PER_PEER` resident DATA jobs, so one more
/// worker keeps another peer's verification from waiting on it.
pub(crate) const WORKERS: usize = crate::limits::SMTP_DATA_PER_PEER + 1;
// Only a transaction holding resident DATA waits here. With at most one such
// job queued, it starts within one budget and then runs for its own.
const _: () = assert!(WORKERS + 1 >= crate::limits::SMTP_DATA_JOBS);
pub(super) const FINAL_WAIT_MS: u64 = 2 * BUDGET_MS;

pub(super) struct MessageAuthentication {
    pub(super) dkim: dkim::Report,
    pub(super) dmarc: dmarc::PendingReport,
}

impl MessageAuthentication {
    pub(super) fn unavailable() -> Self {
        Self {
            dkim: dkim::Report::unavailable(),
            dmarc: dmarc::PendingReport::complete(dmarc::Report::unavailable()),
        }
    }
}

struct ObservationDns<'a>(Option<Resolver<'a>>);
impl Dns for ObservationDns<'_> {
    fn exists(&mut self, name: &str) -> Result<bool, DnsError> {
        self.0.as_mut().ok_or(DnsError::Unavailable)?.exists(name)
    }

    fn lookup(&mut self, name: &str, kind: Query) -> Result<Option<Vec<Record>>, DnsError> {
        self.0
            .as_mut()
            .ok_or(DnsError::Unavailable)?
            .lookup(name, kind)
    }
}

struct Message<'a> {
    raw: &'a [u8],
    header_limit: usize,
    envelope: &'a crate::smtp_session::Envelope,
    spf: Option<crate::spf::Outcome>,
}

fn evaluate_message<D: Dns>(
    admission: &td_alloc::Alloc,
    message: Message<'_>,
    dns: &mut D,
    now: u64,
    current: &dyn Fn() -> bool,
    dkim_done: &dyn Fn(&mut D),
) -> MessageAuthentication {
    let author = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dmarc::author::domain(admission, message.raw, message.header_limit, current)
    }))
    .unwrap_or(Err(dmarc::author::Error::Unavailable));
    let dkim = dkim::evaluate(
        admission,
        message.raw,
        message.header_limit,
        dns,
        now,
        current,
        author.as_deref().ok(),
    );
    dkim_done(dns);
    let observe_dmarc = || {
        let author = match author {
            Ok(author) => author,
            Err(dmarc::author::Error::Invalid) => {
                return dmarc::PendingReport::complete(dmarc::Report::invalid_author());
            }
            Err(dmarc::author::Error::Unavailable) => {
                return dmarc::PendingReport::complete(dmarc::Report::unavailable());
            }
        };
        let domain =
            crate::spf::mailfrom_identity(&message.envelope.ehlo, &message.envelope.reverse_path)
                .map(|(_, domain)| domain);
        dmarc::evaluate(admission, author, domain, message.spf, &dkim, dns, current)
    };
    // A failed DMARC worker operation cannot erase completed signature results.
    let dmarc = std::panic::catch_unwind(std::panic::AssertUnwindSafe(observe_dmarc))
        .unwrap_or_else(|_| dmarc::PendingReport::complete(dmarc::Report::unavailable()));
    MessageAuthentication { dkim, dmarc }
}

impl<'s, 'cfg, B: Storage> Receiving<'s, 'cfg, B> {
    pub(super) fn verify_message(
        &self,
        slots: &[Cell<Slot<'s, 'cfg, '_, B>>],
        finished: &AtomicBool,
        control: &Control,
        servers: &[SocketAddr],
        mut packet: Vec<u8>,
    ) {
        let clock = RuntimeClock::new();
        let mut entropy = td_crypto::SystemEntropy::try_new().ok();
        while !finished.load(Ordering::Acquire) {
            let mut worked = false;
            let mut contended = false;
            for cell in slots {
                if !cell.owned(Owner::Dkim) {
                    continue;
                }
                let mut slot = match cell.slot.try_lock() {
                    Ok(slot) => slot,
                    Err(std::sync::TryLockError::WouldBlock) => {
                        contended = true;
                        continue;
                    }
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        control.fail();
                        return;
                    }
                };
                if !cell.owned(Owner::Dkim) {
                    continue;
                }
                let Phase::AwaitAuthentication { until } = slot.phase else {
                    continue;
                };
                if slot.authentication.is_some() {
                    continue;
                }
                cell.assign(Owner::Verifying);
                let observe = || {
                    let raw = slot.delivery.as_ref()?.dkim_input()?;
                    // Sample the worker's DNS clock first so the conversion cannot
                    // extend the receiver's absolute wait from the final dot.
                    let origin = clock.monotonic().ok()?;
                    let time = self.clock.sample().ok()?;
                    let remaining = until.0.checked_sub(time.monotonic.0)?.min(BUDGET_MS);
                    let deadline = Deadline::after(origin, remaining).ok()?;
                    let dkim_end = Deadline::after(origin, dkim_part(remaining)).ok()?;
                    let part = std::cell::Cell::new(dkim_end);
                    let current = || {
                        !finished.load(Ordering::Acquire)
                            && !control.stop_requested()
                            && clock.monotonic().is_ok_and(|now| !part.get().expired(now))
                    };
                    if !current() {
                        return None;
                    }
                    let admission = td_alloc::Alloc::UNLIMITED;
                    let dns = entropy
                        .as_mut()
                        .and_then(|random| {
                            Resolver::new(
                                &admission,
                                servers,
                                &clock,
                                deadline,
                                random,
                                &mut packet,
                            )
                            .ok()
                        })
                        .map(|mut resolver| {
                            resolver.set_deadline(dkim_end);
                            resolver.while_current(&current)
                        });
                    let envelope = slot
                        .connection
                        .as_ref()?
                        .network()
                        .ok()?
                        .session()
                        .envelope()?;
                    Some(evaluate_message(
                        &admission,
                        Message {
                            raw,
                            header_limit: self.resources.limits().header_bytes,
                            envelope,
                            spf: slot.spf_result,
                        },
                        &mut ObservationDns(dns),
                        u64::try_from(time.utc_ms.div_euclid(1000)).ok()?,
                        &current,
                        &|dns: &mut ObservationDns<'_>| {
                            part.set(deadline);
                            if let Some(resolver) = &mut dns.0 {
                                resolver.set_deadline(deadline);
                            }
                        },
                    ))
                };
                // A verifier failure must release the transaction for ordinary custody.
                let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(observe))
                    .ok()
                    .flatten()
                    .unwrap_or_else(MessageAuthentication::unavailable);
                slot.authentication = Some(report);
                cell.assign(Owner::Network);
                drop(slot);
                worked = true;
                control.smtp_wake.notify();
            }
            if !worked && !finished.load(Ordering::Acquire) {
                if contended {
                    thread::park_timeout(super::SCAN);
                } else {
                    thread::park();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spf;

    struct Policy;
    impl Dns for Policy {
        fn exists(&mut self, _: &str) -> Result<bool, DnsError> {
            Err(DnsError::Unavailable)
        }
        fn lookup(&mut self, name: &str, kind: Query) -> Result<Option<Vec<Record>>, DnsError> {
            assert_eq!(kind, Query::Txt);
            assert_eq!(name, "_dmarc.author.example");
            Ok(Some(vec![Record::Text(
                b"v=DMARC1; p=reject; aspf=s; adkim=s".to_vec(),
            )]))
        }
    }

    #[test]
    fn final_spf_uses_only_the_session_mail_from_identity() {
        for (reverse, spf, expected) in [
            ("", spf::Outcome::Pass, "pass"),
            ("sender@other.example", spf::Outcome::Pass, "fail"),
            ("sender@author.example", spf::Outcome::Fail, "fail"),
        ] {
            let envelope = crate::smtp_session::Envelope {
                ehlo: "author.example".into(),
                reverse_path: reverse.into(),
                recipients: Vec::new(),
                eight_bit: false,
                declared_bytes: None,
            };
            let run = |limit| {
                evaluate_message(
                    &td_alloc::Alloc::new(limit),
                    Message {
                        raw: b"From: Sender <owner@author.example>\r\n\r\nbody\r\n",
                        header_limit: 4096,
                        envelope: &envelope,
                        spf: None,
                    },
                    &mut Policy,
                    0,
                    &|| true,
                    &|_| (),
                )
            };
            let mut completed = false;
            for limit in 0..=10 {
                let report = run(limit);
                assert!(report.dkim.signatures.is_empty());
                // The author and the first field take one each.
                assert_eq!(report.dkim.incomplete, limit < 2);
                let outcome = report.dmarc.finish(spf).outcome;
                if outcome == dmarc::Outcome::Temperror {
                    assert!(!completed);
                } else {
                    assert_eq!(outcome.as_str(), expected);
                    completed = true;
                }
            }
            assert!(completed);
        }
    }

    /// No form of From that leaves its domain open puts a message in Inbox
    /// that names a domain whose policy would keep it out.
    #[test]
    fn a_from_field_that_hides_the_author_goes_to_junk() {
        let envelope = crate::smtp_session::Envelope {
            ehlo: "other.example".into(),
            reverse_path: "sender@other.example".into(),
            recipients: Vec::new(),
            eight_bit: false,
            declared_bytes: None,
        };
        let run = |admission, from: &str, current: &dyn Fn() -> bool| {
            let raw = format!("{from}Subject: Hello\r\n\r\nbody\r\n");
            let message = Message {
                raw: raw.as_bytes(),
                header_limit: 256 * 1024,
                envelope: &envelope,
                spf: Some(spf::Outcome::Pass),
            };
            evaluate_message(admission, message, &mut Policy, 0, current, &|_| ())
                .dmarc
                .finish(spf::Outcome::Pass)
        };
        static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
        let unlimited = &UNLIMITED;
        let plain = "From: ceo@author.example\r\n";
        for from in [
            plain.to_owned(),
            format!("From: owner@other.example\r\n{plain}"),
            format!("{plain}From: owner@other.example\r\n"),
            "From: ceo@author.example, owner@other.example\r\n".to_owned(),
            "From: ceo@author.example x\r\n".to_owned(),
            format!("From:{}ceo@author.example\r\n", "\r\n ".repeat(6000)),
            format!(
                "From: {}{}ceo@author.example\r\n",
                "(".repeat(40),
                ")".repeat(40)
            ),
            "From: ceo@\u{e4}uthor.example\r\n".to_owned(),
            "From: ceo\r\n".to_owned(),
            String::new(),
        ] {
            let report = run(unlimited, &from, &|| true);
            assert!(report.junk(), "{from:.60} {report:?}");
        }
        // What the receiver fails to do says nothing of the message.
        assert!(!run(unlimited, plain, &|| false).junk());
        assert!(!run(&td_alloc::Alloc::new(0), plain, &|| true).junk());
    }

    /// Four slow signing domains, or more signatures and tags than the
    /// verifier examines, leave a forged author a definite failure.
    #[test]
    fn a_sender_cannot_soften_the_authors_policy() {
        let admission = td_alloc::Alloc::UNLIMITED;
        struct Slow<'a> {
            now: &'a std::cell::Cell<u64>,
            until: &'a std::cell::Cell<u64>,
        }
        impl Dns for Slow<'_> {
            fn exists(&mut self, _: &str) -> Result<bool, DnsError> {
                Err(DnsError::Unavailable)
            }
            fn lookup(&mut self, name: &str, kind: Query) -> Result<Option<Vec<Record>>, DnsError> {
                if self.now.get() >= self.until.get() {
                    return Err(DnsError::Unavailable);
                }
                if name.ends_with(".slow.example") {
                    self.now.set(self.until.get());
                    return Err(DnsError::Unavailable);
                }
                if name.ends_with("._domainkey.author.example") {
                    return Ok(None);
                }
                self.now.set(self.now.get() + 100);
                Policy.lookup(name, kind)
            }
        }
        let signature = |domain: &str, extra: &str| {
            format!(
                "DKIM-Signature: v=1; a=ed25519-sha256; d={domain}; s=s; h=from; bh={}=; b=QQ==;{extra}\r\n",
                "A".repeat(43)
            )
        };
        let long = format!(" x={};", "y".repeat(16 * 1024));
        let tags = (0..64).map(|n| format!(" x{n}=;")).collect::<String>();
        let envelope = crate::smtp_session::Envelope {
            ehlo: "other.example".into(),
            reverse_path: "sender@other.example".into(),
            recipients: Vec::new(),
            eight_bit: false,
            declared_bytes: None,
        };
        for (fields, reported) in [
            (signature("slow.example", ""), 1),
            (signature("slow.example", "").repeat(4), 4),
            (
                format!(
                    "{}{}DKIM-Signature: garbage\r\n",
                    signature("slow.example", ""),
                    signature("late.example", "")
                ),
                3,
            ),
            (signature("author.example", "").repeat(5), 4),
            ("DKIM-Signature: garbage\r\n".repeat(5), 4),
            (signature("author.example", &long), 1),
            (signature("author.example", &tags), 1),
            ("X: 1\r\n".repeat(2_000), 0),
        ] {
            let raw = format!("{fields}From: Sender <owner@author.example>\r\n\r\nbody\r\n");
            let now = std::cell::Cell::new(0);
            let until = std::cell::Cell::new(dkim_part(BUDGET_MS));
            let report = evaluate_message(
                &admission,
                Message {
                    raw: raw.as_bytes(),
                    header_limit: 256 * 1024,
                    envelope: &envelope,
                    spf: Some(spf::Outcome::Fail),
                },
                &mut Slow {
                    now: &now,
                    until: &until,
                },
                0,
                &|| now.get() < until.get(),
                &|_| until.set(BUDGET_MS),
            );
            assert_eq!(report.dkim.signatures.len(), reported, "{fields:.60}");
            let dmarc = report.dmarc.finish(spf::Outcome::Fail);
            assert_eq!(dmarc.outcome, dmarc::Outcome::Fail, "{fields:.60}");
            assert!(dmarc.junk());
        }
        // A key of the author's own domain that cannot be read stays open,
        // even behind signatures of others.
        struct Down;
        impl Dns for Down {
            fn exists(&mut self, _: &str) -> Result<bool, DnsError> {
                Err(DnsError::Unavailable)
            }
            fn lookup(&mut self, name: &str, kind: Query) -> Result<Option<Vec<Record>>, DnsError> {
                if name == "s._domainkey.author.example" {
                    return Err(DnsError::Temporary);
                }
                Policy.lookup(name, kind)
            }
        }
        let raw = format!(
            "{}{}From: Sender <owner@author.example>\r\n\r\nbody\r\n",
            "DKIM-Signature: garbage\r\n".repeat(4),
            signature("author.example", "")
        );
        let report = evaluate_message(
            &admission,
            Message {
                raw: raw.as_bytes(),
                header_limit: 4096,
                envelope: &envelope,
                spf: Some(spf::Outcome::Fail),
            },
            &mut Down,
            0,
            &|| true,
            &|_| (),
        );
        assert_eq!(
            report
                .dkim
                .signatures
                .first()
                .and_then(|s| s.domain.as_deref()),
            Some("author.example")
        );
        assert_eq!(
            report.dmarc.finish(spf::Outcome::Fail).outcome,
            dmarc::Outcome::Temperror
        );
    }
}
