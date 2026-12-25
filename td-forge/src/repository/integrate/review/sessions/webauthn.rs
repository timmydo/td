//! A discoverable ES256 credential. Registration only proposes a public
//! key to the SSH operator. Only an assertion can start a session.
use super::credentials::{Credential, Store};
use super::waiting::{Purpose, State, Ticket};
use super::*;
use td_primitives::ec::p256;

#[derive(Clone, Copy)]
pub(super) struct Challenge {
    pub nonce: Digest32,
    pub handle: Option<Digest32>,
}

fn field<'a>(fields: &mut std::str::Split<'_, char>, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    let raw = fields.next()?;
    if raw.is_empty() {
        return None;
    }
    let mut padded = [b'='; 1024];
    let text = padded.get_mut(..raw.len().next_multiple_of(4))?;
    for (dst, src) in text.iter_mut().zip(raw.bytes()) {
        *dst = match src {
            b'-' => b'+',
            b'_' => b'/',
            c if c.is_ascii_alphanumeric() => c,
            _ => return None,
        };
    }
    let n = td_encoding::from_base64_into(text, buf)?;
    buf.get(..n)
}

pub(super) fn base64<'a>(input: &Digest32, buf: &'a mut [u8; 44]) -> Option<&'a str> {
    td_encoding::base64_into(input, buf)?;
    std::str::from_utf8(buf).ok()
}

enum Proof {
    Registration(Credential),
    Assertion,
}

impl Challenge {
    // W3C WebAuthn §5.8.1.2, limited verification. No other parser
    // consumes the suffix. The signature covers the entire original JSON.
    fn client_data(&self, host: &str, json: &[u8]) -> Option<()> {
        let mut buf = [0; 44];
        td_encoding::base64_into(&self.nonce, &mut buf)?;
        for byte in &mut buf {
            match *byte {
                b'+' => *byte = b'-',
                b'/' => *byte = b'_',
                _ => {}
            }
        }
        let challenge = std::str::from_utf8(&buf).ok()?.strip_suffix('=')?;
        let op = if self.handle.is_some() {
            "create"
        } else {
            "get"
        };
        let mut prefix = [0; 512];
        let expected=format_into(&mut prefix,
            format_args!(
                r#"{{"type":"webauthn.{op}","challenge":"{challenge}","origin":"https://{host}","crossOrigin":false"#
            )
        ).ok()?;
        let tail = json.strip_prefix(expected.as_bytes())?;
        (tail == b"}" || (tail.starts_with(b",") && tail.ends_with(b"}"))).then_some(())
    }

    fn verify(&self, host: &str, fields: &str, store: &Store) -> Option<Proof> {
        let mut fields = fields.split('.');
        let mut json = [0; 640];
        let mut auth = [0; 640];
        let client = field(&mut fields, &mut json)?;
        self.client_data(host, client)?;
        let auth = field(&mut fields, &mut auth)?;
        let (rp, rest) = auth.split_first_chunk::<32>()?;
        let (&flags, rest) = rest.split_first()?;
        let (count, extra) = rest.split_first_chunk::<4>()?;
        let count = u32::from_be_bytes(*count);
        let backup = flags & 0x18;
        // UP and UV are mandatory. Only creation carries AT. BS needs BE.
        if *rp != Sha256::digest(host.as_bytes())
            || flags & 0x67 != if self.handle.is_some() { 0x45 } else { 0x05 }
            || backup == 0x10
        {
            return None;
        }
        if let Some(handle) = self.handle {
            let (_, data) = extra.split_first_chunk::<16>()?;
            let (len, data) = data.split_first_chunk::<2>()?;
            let (id, data) = data.split_at_checked(usize::from(u16::from_be_bytes(*len)))?;
            if id.is_empty() || fields.next().is_some() {
                return None;
            }
            let (public, extensions) = es256(data)?;
            check_extensions(flags, extensions)?;
            return Some(Proof::Registration(Credential {
                id: Sha256::digest(id),
                handle,
                public,
                backup,
                count,
            }));
        }
        check_extensions(flags, extra)?;
        let id = Sha256::digest(field(&mut fields, &mut [0; 640])?);
        let mut handle = [0; 32];
        let handle = field(&mut fields, &mut handle)?;
        let mut signature = [0; 72];
        let signature = field(&mut fields, &mut signature)?;
        if fields.next().is_some() {
            return None;
        }
        store
            .authenticate(id, |key| {
                if key.handle != handle
                    || key.backup & 8 != backup & 8
                    || (key.count != 0 && count <= key.count)
                {
                    return None;
                }
                let mut message = Sha256::new();
                message.update(auth);
                message.update(&Sha256::digest(client));
                p256::verify(&key.public, &message.finalize(), signature).ok()?;
                key.count = count;
                key.backup = backup;
                Some(())
            })
            .ok()?;
        Some(Proof::Assertion)
    }
}

// Canonical COSE_Key {1:2, 3:-7, -1:1, -2:x, -3:y}. Accept no
// optional parameters, alternate algorithms or compressed coordinates.
fn es256(data: &[u8]) -> Option<([u8; 65], &[u8])> {
    let data = data.strip_prefix(&[0xa5, 1, 2, 3, 0x26, 0x20, 1, 0x21, 0x58, 32])?;
    let (x, data) = data.split_first_chunk::<32>()?;
    let (y, extensions) = data
        .strip_prefix(&[0x22, 0x58, 32])?
        .split_first_chunk::<32>()?;
    let mut point = [4; 65];
    point.get_mut(1..33)?.copy_from_slice(x);
    point.get_mut(33..)?.copy_from_slice(y);
    Some((p256::uncompressed(&point).ok()?, extensions))
}

// No extension affects policy. Keep any extension map in the signed input.
fn check_extensions(flags: u8, bytes: &[u8]) -> Option<()> {
    if flags & 0x80 == 0 {
        bytes.is_empty().then_some(())
    } else {
        matches!(bytes.first(), Some(0xa0..=0xbb)).then_some(())
    }
}

pub(super) enum Response {
    Prompt(Ticket, Challenge),
    Approval(u128),
    Enrolled,
    SignedIn(Id),
}

impl Sessions {
    /// One step of a ceremony. A visitor leaves nothing behind here: the
    /// ticket carries the ceremony, and a proposed key comes back from the
    /// browser after the operator approved its code.
    pub(super) fn passkey(
        &mut self,
        host: &str,
        form: &str,
        ticket: Option<Ticket>,
        now: Instant,
    ) -> io::Result<Response> {
        let store = self.passkeys.as_ref().ok_or_else(invalid)?;
        let begin = match form {
            "register" => Some(Purpose::Register),
            "signin" => Some(Purpose::SignIn),
            _ => None,
        };
        if let Some(purpose) = begin {
            let ticket = self.waiting.issue(purpose, now)?;
            let challenge = self.waiting.challenge(&ticket, purpose);
            return Ok(Response::Prompt(ticket, challenge));
        }
        let ticket = ticket.ok_or_else(invalid)?;
        let (purpose, expires) = [Purpose::SignIn, Purpose::Register]
            .into_iter()
            .find_map(|p| Some((p, self.waiting.admit(&ticket, p, now)?)))
            .ok_or_else(invalid)?;
        let challenge = self.waiting.challenge(&ticket, purpose);
        if purpose == Purpose::SignIn {
            self.waiting.answerable(&challenge, now)?;
        }
        let proof = challenge.verify(host, form, store).ok_or_else(invalid)?;
        let Proof::Registration(key) = proof else {
            self.waiting.answer(&challenge, expires, now)?;
            return Ok(Response::SignedIn(Self::activate(&mut self.active, now)?));
        };
        let code = self.waiting.registration(&ticket, &key.digest());
        match self.waiting.state(Purpose::Register, code, now) {
            State::Unknown => Ok(Response::Approval(code)),
            State::Used => Err(invalid()),
            State::Approved(place) => {
                place.spend();
                store.enroll(key)?;
                Ok(Response::Enrolled)
            }
        }
    }
}
