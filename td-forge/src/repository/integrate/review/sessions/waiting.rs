//! A browser that has not signed in holds its own state: the cookie names
//! the purpose and expiry of its sign-in under this process's key. Only an
//! operator's approval, or an assertion that verified, takes a place here.
use super::*;
use td_primitives::hmac;

const PLACES: usize = 64;
const BODY: usize = 1 + 8 + 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Purpose {
    Pair = 1,
    SignIn = 2,
    Register = 3,
}

/// The waiting cookie: purpose, expiry in milliseconds since the handler
/// started, 32 random bytes and the tag over them.
#[derive(Clone, Copy)]
pub(super) struct Ticket {
    body: [u8; BODY],
    tag: Digest32,
}

impl std::fmt::Display for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.body.iter().chain(&self.tag) {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl Ticket {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let mut raw = [0; BODY + 32];
        if td_encoding::from_hex_into(text.as_bytes(), &mut raw)? != raw.len() {
            return None;
        }
        let (body, tag) = raw.split_first_chunk()?;
        Some(Self {
            body: *body,
            tag: tag.try_into().ok()?,
        })
    }
}

#[derive(Clone, Copy)]
struct Place {
    value: Digest32,
    expires: Instant,
    used: bool,
}

type Places = [Option<Place>; PLACES];

fn find(places: &mut Places, value: Digest32, now: Instant) -> Option<&mut Place> {
    places
        .iter_mut()
        .flatten()
        .find(|p| now < p.expires && td_primitives::ct::eq(&p.value, &value))
}

fn free(places: &mut Places, now: Instant) -> io::Result<&mut Option<Place>> {
    places
        .iter_mut()
        .find(|p| p.is_none_or(|p| p.expires <= now))
        .ok_or_else(|| io::ErrorKind::WouldBlock.into())
}

/// An approval the operator may type, by the command that carries it.
fn approval(purpose: Purpose, code: u128) -> Digest32 {
    let mut value = [0; 32];
    let (head, tail) = value.split_at_mut(16);
    head.fill(purpose as u8);
    tail.copy_from_slice(&code.to_be_bytes());
    value
}

pub(super) struct Waiting {
    key: Digest32,
    start: Instant,
    approved: Places,
    answered: Places,
}

impl Waiting {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self {
            key: random()?,
            start: Instant::now(),
            approved: [None; PLACES],
            answered: [None; PLACES],
        })
    }

    /// Ends every waiting sign-in: a new key refuses the old cookies.
    /// Without one they still count, so what was approved is spent and
    /// what was used stays known.
    pub(super) fn revoke(&mut self) -> io::Result<()> {
        for place in self.approved.iter_mut().flatten() {
            place.used = true;
        }
        *self = Self {
            start: self.start,
            ..Self::new()?
        };
        Ok(())
    }

    fn mac(&self, label: &[u8], parts: [&[u8]; 2]) -> Digest32 {
        let [first, second] = parts;
        hmac::mac::<Sha256>(&self.key, &[label, b"\0", first, second])
    }

    pub(super) fn issue(&self, purpose: Purpose, now: Instant) -> io::Result<Ticket> {
        let expires = (now + PENDING).saturating_duration_since(self.start);
        let expires = u64::try_from(expires.as_millis()).map_err(|_| invalid())?;
        let mut body = [0; BODY];
        let (head, rest) = body.split_at_mut(1);
        let (time, nonce) = rest.split_at_mut(8);
        head.fill(purpose as u8);
        time.copy_from_slice(&expires.to_be_bytes());
        nonce.copy_from_slice(&random::<32>()?);
        Ok(Ticket {
            tag: self.mac(b"ticket", [&body, b""]),
            body,
        })
    }

    /// When an unexpired ticket issued here for this purpose ends.
    pub(super) fn admit(&self, ticket: &Ticket, purpose: Purpose, now: Instant) -> Option<Instant> {
        if !td_primitives::ct::eq(&self.mac(b"ticket", [&ticket.body, b""]), &ticket.tag) {
            return None;
        }
        let (&kind, rest) = ticket.body.split_first()?;
        let expires = Duration::from_millis(u64::from_be_bytes(*rest.first_chunk()?));
        let expires = self.start.checked_add(expires)?;
        (kind == purpose as u8 && now < expires).then_some(expires)
    }

    /// The ceremony's challenge and, to create a key, its user handle.
    pub(super) fn challenge(&self, ticket: &Ticket, purpose: Purpose) -> Challenge {
        let part = |label| self.mac(label, [&ticket.body, b""]);
        Challenge {
            nonce: part(b"challenge"),
            handle: (purpose == Purpose::Register).then(|| part(b"handle")),
        }
    }

    fn code(&self, label: &[u8], ticket: &Ticket, bound: &[u8]) -> u128 {
        self.mac(label, [&ticket.body, bound])
            .iter()
            .take(16)
            .fold(0, |code, &byte| code << 8 | u128::from(byte))
    }

    pub(super) fn pairing(&self, ticket: &Ticket) -> u64 {
        (self.code(b"pair", ticket, b"") >> 64) as u64
    }

    /// The approval an unexpired pairing ticket waits on, once given.
    pub(super) fn paired(&mut self, ticket: &Ticket, now: Instant) -> Option<Approved<'_>> {
        self.admit(ticket, Purpose::Pair, now)?;
        let code = self.pairing(ticket).into();
        match self.state(Purpose::Pair, code, now) {
            State::Approved(place) => Some(place),
            _ => None,
        }
    }

    /// The code covers the proposed key, so an approval enrolls that alone.
    pub(super) fn registration(&self, ticket: &Ticket, key: &Digest32) -> u128 {
        self.code(b"register", ticket, key)
    }

    /// The operator's word for a code, once. The code cannot be checked
    /// here, only by the browser that shows it.
    pub(super) fn approve(&mut self, purpose: Purpose, code: u128, now: Instant) -> bool {
        let value = approval(purpose, code);
        let place = Place {
            value,
            expires: now + PENDING,
            used: false,
        };
        find(&mut self.approved, value, now).is_none()
            && free(&mut self.approved, now)
                .map(|free| *free = Some(place))
                .is_ok()
    }

    /// A used approval keeps its place until it expires, so the same code
    /// cannot be approved again either.
    pub(super) fn state(&mut self, purpose: Purpose, code: u128, now: Instant) -> State<'_> {
        match find(&mut self.approved, approval(purpose, code), now) {
            None => State::Unknown,
            Some(place) if place.used => State::Used,
            Some(place) => State::Approved(Approved(place)),
        }
    }

    /// Refuses a challenge that was answered, or whose answer could not be
    /// remembered. Verifying one stores what the key reports, so ask first.
    pub(super) fn answerable(&mut self, challenge: &Challenge, now: Instant) -> io::Result<()> {
        if find(&mut self.answered, challenge.nonce, now).is_some() {
            return Err(invalid());
        }
        free(&mut self.answered, now).map(drop)
    }

    /// Takes a challenge whose assertion verified, once, and remembers it
    /// until its ticket ends.
    pub(super) fn answer(
        &mut self,
        challenge: &Challenge,
        expires: Instant,
        now: Instant,
    ) -> io::Result<()> {
        self.answerable(challenge, now)?;
        *free(&mut self.answered, now)? = Some(Place {
            value: challenge.nonce,
            expires,
            used: true,
        });
        Ok(())
    }
}

pub(super) enum State<'a> {
    Unknown,
    Used,
    Approved(Approved<'a>),
}

pub(super) struct Approved<'a>(&'a mut Place);

impl Approved<'_> {
    pub(super) fn spend(self) {
        self.0.used = true;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_is_bound_to_its_key_purpose_expiry_and_every_byte() {
        let now = Instant::now();
        let desk = Waiting::new().unwrap();
        let ticket = desk.issue(Purpose::SignIn, now).unwrap();
        let text = ticket.to_string();
        assert_eq!(text.len(), 2 * (BODY + 32));
        let last = now + PENDING - Duration::from_millis(2);
        assert!(desk.admit(&ticket, Purpose::SignIn, last).is_some());
        assert!(desk
            .admit(&ticket, Purpose::SignIn, now + PENDING)
            .is_none());
        for other in [Purpose::Pair, Purpose::Register] {
            assert!(desk.admit(&ticket, other, now).is_none());
        }
        let raw = td_encoding::from_hex(&text).unwrap();
        for at in 0..raw.len() {
            let mut bad = raw.clone();
            *bad.get_mut(at).unwrap() ^= 1;
            let bad = Ticket::parse(&td_encoding::hex(&bad)).unwrap();
            for purpose in [Purpose::Pair, Purpose::SignIn, Purpose::Register] {
                assert!(desk.admit(&bad, purpose, now).is_none(), "{at}");
            }
        }
        for bad in ["", "ab", &text.to_uppercase(), &format!("{text}00")] {
            assert!(Ticket::parse(bad).is_none());
        }
        // Another process, or this one after a revocation.
        assert!(Waiting::new()
            .unwrap()
            .admit(&ticket, Purpose::SignIn, now)
            .is_none());
    }

    #[test]
    fn a_challenge_and_its_codes_differ_by_ticket_and_do_not_show_it() {
        let now = Instant::now();
        let desk = Waiting::new().unwrap();
        let [a, b] = [0; 2].map(|_| desk.issue(Purpose::Register, now).unwrap());
        let of = |t: &Ticket| {
            let c = desk.challenge(t, Purpose::Register);
            [c.nonce, c.handle.unwrap(), t.tag]
        };
        let (first, second) = (of(&a), of(&b));
        assert_eq!(first, of(&a));
        for (i, value) in first.iter().enumerate() {
            assert!(!second.contains(value));
            assert_eq!(first.iter().position(|v| v == value), Some(i));
        }
        assert_ne!(desk.pairing(&a), desk.pairing(&b));
        let key = [1; 32];
        assert_ne!(desk.registration(&a, &key), desk.registration(&b, &key));
        assert_ne!(desk.registration(&a, &key), desk.registration(&a, &[2; 32]));
        assert!(desk.challenge(&a, Purpose::SignIn).handle.is_none());
    }

    #[test]
    fn approvals_and_answers_are_bounded_and_single_use() {
        let now = Instant::now();
        let mut desk = Waiting::new().unwrap();
        assert!(desk.approve(Purpose::Pair, 7, now));
        assert!(matches!(
            desk.state(Purpose::Register, 7, now),
            State::Unknown
        ));
        if let State::Approved(place) = desk.state(Purpose::Pair, 7, now) {
            place.spend();
        }
        assert!(matches!(desk.state(Purpose::Pair, 7, now), State::Used));
        for code in 0..PLACES as u128 - 1 {
            assert!(desk.approve(Purpose::Register, code, now));
        }
        assert!(!desk.approve(Purpose::Register, 99, now));
        assert!(desk.approve(Purpose::Register, 99, now + PENDING));

        let asked = || {
            let ticket = desk.issue(Purpose::SignIn, now).unwrap();
            let expires = desk.admit(&ticket, Purpose::SignIn, now).unwrap();
            (desk.challenge(&ticket, Purpose::SignIn), expires)
        };
        let all = [0; PLACES + 1].map(|_| asked());
        let (last, rest) = all.split_last().unwrap();
        for (challenge, expires) in rest {
            desk.answer(challenge, *expires, now).unwrap();
            assert!(desk.answer(challenge, *expires, now).is_err());
        }
        let full = desk.answer(&last.0, last.1, now).unwrap_err();
        assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
        desk.answer(&last.0, last.1, now + PENDING).unwrap();
    }
}
