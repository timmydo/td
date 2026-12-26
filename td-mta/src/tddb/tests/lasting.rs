//! A server after years at work. What it counts and keeps grows with every
//! message, so whatever is held to a number here is held to a very low one.
use super::{
    changes::{emails, set},
    relaying::{select, Closed, Process, FLOOR},
    sending::{drafted, hand_in, states},
    *,
};
use crate::{
    route_health::Failure,
    tddb::relay::{attempt::Smarthost, Turn},
    tls_policy::tests::smart_host::{polite, SmartHost},
};

/// Four of whatever may be a thousand.
fn low() -> String {
    td_mta_schema::SCHEMA.replace("< 1024", "< 4")
}

/// The same, and what is kept for 30 days is kept for none.
fn brief() -> &'static str {
    let from = "update submissions set completed_at = $at,";
    let to = "update submissions set completed_at = $at - 2592000000,";
    let schema = low();
    assert_eq!(schema.matches(from).count(), 1);
    schema.replace(from, to).leak()
}

/// What the relay of the configuration selected now does with `host` until
/// `id` is in one of `end`, for a minute at most, and what it could not do.
fn work<H: Smarthost>(
    site: &Site,
    process: &Process,
    host: &mut H,
    id: &str,
    end: [u64; 2],
) -> Vec<Error> {
    let mut refused = Vec::new();
    let until = Instant::now() + Duration::from_secs(60);
    let relay = process.relay(site.service());
    while states(site, id) != end && Instant::now() < until {
        match relay.step(host) {
            Ok(Turn::Done) => {}
            Ok(_) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => refused.push(error),
        }
    }
    refused
}

#[test]
fn nothing_that_is_counted_refuses_or_repeats_a_message() {
    let site = Site::with(brief());
    let process = Process::new(1);
    let mut held = Vec::new();
    std::thread::scope(|scope| {
        let mut host = SmartHost::new(scope, &polite);
        for round in 1..=12 {
            let mut service = site.service();
            service.quotas.queue_submissions = 2;
            let sent = hand_in(
                service,
                &site.password,
                &drafted(&site, json!({})),
                json!({}),
            );
            let id = sent["created"]["s"]["id"].as_str();
            let id = id.unwrap_or_else(|| panic!("{round}: {sent}"));
            // The smart host is not reached, then refuses the password until
            // it is set again, then takes the message.
            let mut refused = work(&site, &process, &mut Closed(Failure::Network), id, [3, 3]);
            std::thread::sleep(FLOOR);
            let relay = process.relay(site.service());
            for _ in 0..60 {
                match relay.step(&mut Closed(Failure::Auth)) {
                    Ok(Turn::Done) => break,
                    Ok(_) => std::thread::sleep(Duration::from_millis(50)),
                    Err(error) => refused.push(error),
                }
            }
            select(&site);
            refused.extend(work(&site, &process, &mut host, id, [4, 4]));
            let taken = host.taken().len();
            assert_eq!((taken, &refused[..]), (round, &[][..]), "{round}");
            let relay = process.relay(site.service());
            for _ in 0..20 {
                if relay.retain() == Ok(Turn::Idle) {
                    break;
                }
            }
            let gone = set(&site, &site.phone, json!({"destroy": emails(&site)}));
            assert_eq!(gone["notDestroyed"], json!(null), "{round}");
            held.push(holdings(&site));
        }
    });
    assert_eq!(held[1], held[11], "{held:?}");
}
