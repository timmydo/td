//! RFC 8448's handshakes, step by step: the schedule, the transcript and the
//! records come out as the RFC printed them.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::super::record::{self, Kind, Opener, Sealer};
use super::super::schedule::{HandshakeSecrets, Transcript};
use super::super::suite::{Hash, Suite};
use super::super::Error;
use td_primitives::curve25519::x25519;
use td_primitives::ec::p256;

const TRACES: &str = include_str!("../../tests/rfc8448.txt");
const SUITE: Suite = Suite::Aes128GcmSha256;

pub(crate) fn unhex(text: &str) -> Vec<u8> {
    let nibble = |digit: u8| (digit as char).to_digit(16).unwrap() as u8;
    text.as_bytes()
        .chunks(2)
        .map(|pair| nibble(pair[0]) << 4 | nibble(pair[1]))
        .collect()
}

/// Every value a trace has under `label`, in order.
pub(crate) fn values(trace: &str, label: &str) -> Vec<Vec<u8>> {
    let prefix = format!("{trace} {label} ");
    TRACES
        .lines()
        .filter_map(|line| line.strip_prefix(&prefix))
        .map(unhex)
        .collect()
}

pub(crate) fn value(trace: &str, label: &str) -> Vec<u8> {
    let mut found = values(trace, label);
    assert_eq!(found.len(), 1, "{trace} {label}");
    found.remove(0)
}

fn open(opener: &mut Opener, bytes: &[u8]) -> Result<(Kind, Vec<u8>), Error> {
    let mut bytes = bytes.to_vec();
    let (kind, header, body) = record::split(&mut bytes)?;
    assert_eq!(kind, Kind::Application);
    opener
        .open(kind, &header, body)
        .map(|(kind, content)| (kind, content.to_vec()))
}

fn seal(sealer: &mut Sealer, kind: Kind, content: &[u8]) -> Vec<u8> {
    let mut out = vec![0xa5; content.len() + record::OVERHEAD];
    let length = sealer.seal(kind, content, &mut out).unwrap();
    assert_eq!(length, out.len());
    out
}

struct Trace {
    name: &'static str,
    /// How many plaintext messages each side sends first.
    hellos: usize,
    transcript: Transcript,
    shared: Vec<u8>,
}

/// Both sides of what follows ServerHello, against each printed value.
fn follow(mut trace: Trace) {
    let name = trace.name;
    let value = |label| value(name, label);
    let sides = |label: &str| {
        let sent = |side| values(name, &format!("{side} {label}")).split_off(trace.hellos);
        (sent("client"), sent("server"))
    };
    let ((client, server), (client_records, server_records)) = (sides("payload"), sides("record"));

    assert_eq!(trace.shared, value("shared"));
    let after_hello = trace.transcript.digest().unwrap();
    let secrets = HandshakeSecrets::new(SUITE, &trace.shared, &after_hello).unwrap();
    assert_eq!(secrets.client.shown(), value("c-hs-traffic"));
    assert_eq!(secrets.server.shown(), value("s-hs-traffic"));

    // The server's flight ends in its Finished: 4 of header and a hash.
    let (before, finished) = server[0].split_at(server[0].len() - 36);
    trace.transcript.update(before);
    let verify = secrets
        .server
        .finished(&trace.transcript.digest().unwrap())
        .unwrap();
    assert_eq!(verify.as_bytes(), &finished[4..]);
    trace.transcript.update(finished);
    let after_server = trace.transcript.digest().unwrap();
    let application = secrets.master.application(&after_server).unwrap();
    assert_eq!(application.client.shown(), value("c-ap-traffic"));
    assert_eq!(application.server.shown(), value("s-ap-traffic"));
    let verify = secrets.client.finished(&after_server).unwrap();
    assert_eq!(client[0][..4], [20, 0, 0, 32]);
    assert_eq!(verify.as_bytes(), &client[0][4..]);

    for (handshake, application, payloads, records) in [
        (secrets.client, application.client, &client, &client_records),
        (secrets.server, application.server, &server, &server_records),
    ] {
        let mut openers = (
            Opener::new(SUITE, handshake.copy()).unwrap(),
            Opener::new(SUITE, application.copy()).unwrap(),
        );
        let mut sealers = (
            Sealer::new(SUITE, handshake).unwrap(),
            Sealer::new(SUITE, application).unwrap(),
        );
        assert_eq!(payloads.len(), records.len());
        for (at, (payload, record)) in payloads.iter().zip(records).enumerate() {
            let (opener, sealer) = match at {
                0 => (&mut openers.0, &mut sealers.0),
                _ => (&mut openers.1, &mut sealers.1),
            };
            let kind = match payload[..] {
                [20 | 8 | 4, ..] => Kind::Handshake,
                [1, 0] => Kind::Alert,
                _ => Kind::Application,
            };
            assert_eq!(open(opener, record), Ok((kind, payload.clone())), "{at}");
            assert_eq!(&seal(sealer, kind, payload), record, "{at}");
        }
    }
}

#[test]
fn the_simple_handshake() {
    let mut transcript = Transcript::new();
    transcript.update(&values("simple", "client payload")[0]);
    transcript.update(&values("simple", "server payload")[0]);
    let transcript = transcript.choose(Hash::Sha256).unwrap();
    let key = |label| <[u8; 32]>::try_from(value("simple", label)).unwrap();
    let shared = x25519::agree(&key("client private"), &key("server public")).unwrap();
    assert_eq!(
        x25519::public_key(&key("client private")),
        key("client public")
    );
    follow(Trace {
        name: "simple",
        hellos: 1,
        transcript,
        shared: shared.to_vec(),
    });
}

#[test]
fn the_retried_handshake() {
    let mut transcript = Transcript::new();
    let client = values("retry", "client payload");
    let server = values("retry", "server payload");
    transcript.update(&client[0]);
    let mut transcript = transcript.retry(Hash::Sha256).unwrap();
    transcript.update(&server[0]);
    transcript.update(&client[1]);
    transcript.update(&server[1]);
    let private = values("retry", "client private").remove(1);
    let private = p256::SecretKey::from_bytes(&private.try_into().unwrap()).unwrap();
    let shared = private.agree(&value("retry", "server public")).unwrap();
    follow(Trace {
        name: "retry",
        hellos: 2,
        transcript,
        shared: shared.to_vec(),
    });
}
