//! Bounded observations of signatures on the original direct SMTP DATA.
use crate::spf::{Dns, DnsError, Query, Record};
use td_crypto::{verify_dkim_sha256, DkimAlgorithm};

mod canon;
mod tags;

pub const MAX_SIGNATURES: usize = 4;
const MAX_FIELDS: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Pass,
    Fail,
    Permerror,
    Temperror,
}
impl Outcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Permerror => "permerror",
            Self::Temperror => "temperror",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Error {
    Invalid,
    /// The message or a key record exceeds a verifier limit.
    Limit,
    RemoteDns,
    Unavailable,
}
type Checked<T> = Result<T, Error>;
impl From<td_alloc::Error> for Error {
    fn from(_: td_alloc::Error) -> Self {
        Self::Unavailable
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignatureResult {
    pub outcome: Outcome,
    pub domain: Option<String>,
    pub selector: Option<String>,
    pub algorithm: Option<DkimAlgorithm>,
    pub key_bits: Option<u16>,
}

#[derive(Clone, Default, Debug, Eq, PartialEq)]
pub struct Report {
    pub signatures: Vec<SignatureResult>,
    /// More signatures may exist, or limits prevented examining all of them.
    pub incomplete: bool,
    /// Time or memory ran out before the domain of every signature within
    /// the limits was known. A limit the message exceeds is not that: the
    /// sender chooses it.
    pub(crate) unavailable: bool,
}
impl Report {
    pub fn unavailable() -> Self {
        Self {
            signatures: Vec::new(),
            incomplete: true,
            unavailable: true,
        }
    }
}

/// How many trailing labels a signature's domain shares with the author's.
/// Signatures are examined from the closest, so one that cannot align never
/// uses up the signature limit or the time before one that can: an aligned
/// domain shares the whole organizational domain.
fn closeness(author: Option<&str>, value: &[u8]) -> usize {
    match author.zip(tags::claimed_domain(value)) {
        Some((author, claimed)) if author.eq_ignore_ascii_case(claimed) => usize::MAX,
        Some((author, claimed)) => author
            .rsplit('.')
            .zip(claimed.rsplit('.'))
            .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
            .count(),
        None => 0,
    }
}

fn alive(current: &dyn Fn() -> bool) -> Checked<()> {
    if current() {
        Ok(())
    } else {
        Err(Error::Unavailable)
    }
}

struct BodyHash {
    relaxed: bool,
    length: Option<u64>,
    digest: [u8; 32],
    /// `length` leaves out nothing.
    whole: bool,
}

struct Evaluation<'a, D> {
    admission: &'a td_alloc::Alloc,
    headers: canon::Headers<'a>,
    bodies: Vec<BodyHash>,
    dns: &'a mut D,
    now: u64,
    current: &'a dyn Fn() -> bool,
}

impl<D: Dns> Evaluation<'_, D> {
    fn body(&mut self, signature: &tags::Signature<'_>) -> Checked<([u8; 32], bool)> {
        let relaxed = signature.relaxed_body;
        let length = signature.length;
        if let Some(cache) = self
            .bodies
            .iter()
            .find(|old| old.relaxed == relaxed && old.length == length)
        {
            return Ok((cache.digest, cache.whole));
        }
        let (digest, whole) = canon::body(self.headers.body, relaxed, length, self.current)?;
        td_alloc::push_in(
            self.admission,
            &mut self.bodies,
            BodyHash {
                relaxed,
                length,
                digest,
                whole,
            },
        )?;
        Ok((digest, whole))
    }

    fn verify(
        &mut self,
        field: td_mime::headers::Field,
        observation: &mut SignatureResult,
    ) -> Checked<Outcome> {
        let tags = tags::Tags::read(self.admission, self.headers.value(field)?)?;
        observation.domain = tags
            .domain()
            .map(|s| td_alloc::string_in(self.admission, s))
            .transpose()?;
        observation.selector = tags
            .selector()
            .map(|s| td_alloc::string_in(self.admission, s))
            .transpose()?;
        observation.algorithm = tags.algorithm();
        if observation.domain.is_none() {
            return Err(Error::Invalid);
        }
        // Even without time, DMARC learns which domain was left unverified.
        alive(self.current)?;
        let signature = tags::Signature::read(self.admission, &tags, self.now)?;
        let mut storage = [0; 253];
        let name = td_alloc::format_into(
            &mut storage,
            format_args!("{}._domainkey.{}", signature.selector, signature.domain),
        )
        .map_err(|_| Error::Invalid)?;
        alive(self.current)?;
        let records = self
            .dns
            .lookup(name, Query::Txt)
            .map_err(|err| match err {
                DnsError::Temporary => Error::RemoteDns,
                DnsError::Unavailable => Error::Unavailable,
                DnsError::Permanent => Error::Invalid,
            })?
            .ok_or(Error::Invalid)?;
        let mut keys = records.into_iter().filter_map(|record| match record {
            Record::Text(value) => Some(value),
            _ => None,
        });
        let key = keys.next().ok_or(Error::Invalid)?;
        // Multiple TXT RRs at one selector do not give us an unambiguous key.
        if keys.next().is_some() {
            return Err(Error::Invalid);
        }
        let key = tags::key(self.admission, &key, &signature)?;
        let digest = canon::header_hash(
            &self.headers,
            field,
            &signature.signed,
            signature.relaxed_header,
            signature.skip.start..signature.skip.end,
            self.current,
        )?;
        alive(self.current)?;
        let result = verify_dkim_sha256(signature.alg, &key, &digest, &signature.signature)
            .map_err(|err| match err {
                td_crypto::Error::Invalid => Error::Invalid,
                _ => Error::Unavailable,
            })?;
        observation.key_bits = Some(result.key_bits);
        alive(self.current)?;
        if !result.verified {
            return Ok(Outcome::Fail);
        }
        let (actual, whole) = self.body(&signature)?;
        alive(self.current)?;
        if actual != signature.body_hash {
            return Ok(Outcome::Fail);
        }
        // Anybody can have added what `l=` leaves out.
        if !whole {
            return Err(Error::Invalid);
        }
        Ok(Outcome::Pass)
    }
}

pub(crate) fn evaluate(
    admission: &td_alloc::Alloc,
    raw: &[u8],
    header_limit: usize,
    dns: &mut impl Dns,
    now_unix: u64,
    current: &dyn Fn() -> bool,
    author: Option<&str>,
) -> Report {
    let headers = match canon::Headers::read(admission, raw, header_limit, current) {
        Ok(headers) => headers,
        Err(error) => {
            return Report {
                unavailable: error == Error::Unavailable,
                ..Report::unavailable()
            }
        }
    };
    let mut evaluation = Evaluation {
        admission,
        headers,
        bodies: Vec::new(),
        dns,
        now: now_unix,
        current,
    };
    let mut report = Report::default();
    let mut last = None;
    loop {
        let headers = &evaluation.headers;
        let next = headers
            .fields
            .iter()
            .enumerate()
            .filter(|(_, field)| {
                headers
                    .name(**field)
                    .is_ok_and(|s| s.eq_ignore_ascii_case(b"DKIM-Signature"))
            })
            .map(|(index, field)| {
                let rank = headers
                    .value(*field)
                    .map_or(0, |value| closeness(author, value));
                (rank, std::cmp::Reverse(index), *field)
            })
            .filter(|(rank, index, _)| last.is_none_or(|last| (*rank, *index) < last))
            .max_by_key(|(rank, index, _)| (*rank, *index));
        let Some((rank, index, field)) = next else {
            break;
        };
        last = Some((rank, index));
        if report.signatures.len() == MAX_SIGNATURES {
            report.incomplete = true;
            break;
        }
        let mut item = SignatureResult {
            outcome: Outcome::Temperror,
            domain: None,
            selector: None,
            algorithm: None,
            key_bits: None,
        };
        let result = evaluation.verify(field, &mut item);
        let timely = current();
        item.outcome = match (timely, result) {
            (_, Err(Error::Invalid)) => Outcome::Permerror,
            (_, Err(Error::Limit)) => {
                report.incomplete = true;
                Outcome::Permerror
            }
            (true, Ok(outcome)) => outcome,
            (true, Err(Error::RemoteDns)) => Outcome::Temperror,
            (false, _) | (_, Err(Error::Unavailable)) => {
                report.incomplete = true;
                Outcome::Temperror
            }
        };
        report.unavailable |= item.outcome == Outcome::Temperror && item.domain.is_none();
        if td_alloc::push_in(admission, &mut report.signatures, item).is_err() {
            report.incomplete = true;
            report.unavailable = true;
            break;
        }
    }
    report.incomplete |= !current();
    report
}

#[cfg(test)]
#[path = "../tests/support/dkim_engine.rs"]
mod tests;
