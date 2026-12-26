//! One certificate's fields, borrowed from its DER.
use super::constraints::Constraints;
use super::der::{self, Reader};
use super::name::ServerName;
use super::{Algorithm, Error, PublicKey};

/// The longest certificate taken, in DER bytes.
pub const MAX_CERTIFICATE: usize = 32 * 1024;

const VERSION_3: &[u8] = &[2];
const EXPLICIT_0: u8 = 0xa0;
const EXPLICIT_3: u8 = 0xa3;

const BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
const KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f];
const EXTENDED_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
const SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];
const NAME_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x1e];
/// The issuer's and the subject's, `[1]` and `[2]`.
const UNIQUE_IDS: &[u8] = &[0x81, 0x82];

const SERVER_AUTH: &[u8] = &[0x2b, 6, 1, 5, 5, 7, 3, 1];
const CLIENT_AUTH: &[u8] = &[0x2b, 6, 1, 5, 5, 7, 3, 2];
const ANY_USAGE: &[u8] = &[0x55, 0x1d, 0x25, 0];

const DIGITAL_SIGNATURE: u16 = 0x8000;
const KEY_CERT_SIGN: u16 = 0x0400;

/// The most extensions one certificate may carry.
const MAX_EXTENSIONS: usize = 64;

/// Which end of a TLS connection a leaf authenticates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Server,
    Client,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ExtendedUsage {
    server: bool,
    client: bool,
    /// `anyExtendedKeyUsage`, which counts for a named anchor alone.
    any: bool,
}

impl ExtendedUsage {
    /// One that states nothing allows everything.
    pub(crate) fn check(usage: Option<Self>, purpose: Purpose) -> Result<(), Error> {
        let allowed = usage.is_none_or(|usage| match purpose {
            Purpose::Server => usage.server,
            Purpose::Client => usage.client,
        });
        if allowed {
            Ok(())
        } else {
            Err(Error::Usage)
        }
    }
}

/// A parsed X.509 v3 certificate. Parsing says nothing of who signed it.
#[derive(Clone, Copy, Debug)]
pub struct Certificate<'a> {
    pub(crate) signed: &'a [u8],
    signature_algorithm: &'a [u8],
    signature: &'a [u8],
    pub(crate) issuer: &'a [u8],
    pub(crate) subject: &'a [u8],
    pub(crate) key: &'a [u8],
    not_before: u64,
    not_after: u64,
    pub(crate) authority: bool,
    pub(crate) path_length: Option<u8>,
    key_usage: Option<u16>,
    pub(crate) extended_usage: Option<ExtendedUsage>,
    pub(crate) alternative_names: Option<&'a [u8]>,
    pub(crate) constraints: Option<Constraints<'a>>,
}

impl<'a> Certificate<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_CERTIFICATE {
            return Err(Error::Limit);
        }
        let mut document = Reader::new(der::whole(bytes, der::SEQUENCE)?);
        let signed = document.element(der::SEQUENCE)?;
        let signature_algorithm = document.take(der::SEQUENCE)?;
        let signature = der::octets(document.take(der::BIT_STRING)?)?;
        document.end()?;

        let mut body = Reader::new(signed.value);
        let version = body.optional(EXPLICIT_0)?.ok_or(Error::Unsupported)?;
        if der::integer(der::whole(version, der::INTEGER)?)? != VERSION_3 {
            return Err(Error::Unsupported);
        }
        // Read by nothing here, so only its form is held: 20 octets, and a zero
        // before them if the first would make it negative.
        let serial = der::integer(body.take(der::INTEGER)?)?;
        let negative = serial.first().is_some_and(|first| first & 0x80 != 0);
        let octets = serial.strip_prefix(&[0]).unwrap_or(serial);
        if octets.len() > 20 || negative || body.take(der::SEQUENCE)? != signature_algorithm {
            return Err(Error::Encoding);
        }
        let issuer = body.take(der::SEQUENCE)?;
        let mut validity = Reader::new(body.take(der::SEQUENCE)?);
        let not_before = der::time(validity.any()?)?;
        let not_after = der::time(validity.any()?)?;
        validity.end()?;
        let subject = body.take(der::SEQUENCE)?;
        let key = body.take(der::SEQUENCE)?;
        let mut certificate = Self {
            signed: signed.encoded,
            signature_algorithm,
            signature,
            issuer,
            subject,
            key,
            not_before,
            not_after,
            authority: false,
            path_length: None,
            key_usage: None,
            extended_usage: None,
            alternative_names: None,
            constraints: None,
        };
        split_key(key)?;
        // The unique identifiers, [1] and [2], are refused as leftovers.
        if let Some(extensions) = body.optional(EXPLICIT_3)? {
            certificate.extensions(der::whole(extensions, der::SEQUENCE)?)?;
        }
        body.end()?;
        // RFC 5280 4.1.2.6 and 4.2.1.10: a CA has a name, and only a CA
        // limits names.
        if certificate.authority && subject.is_empty()
            || !certificate.authority && certificate.constraints.is_some()
        {
            return Err(Error::Encoding);
        }
        Ok(certificate)
    }

    fn extensions(&mut self, bytes: &'a [u8]) -> Result<(), Error> {
        let mut extensions = Reader::new(bytes);
        let mut seen = [&[][..]; MAX_EXTENSIONS];
        let mut slots = seen.iter_mut();
        let mut earlier = 0;
        // Extensions ::= SEQUENCE SIZE (1..MAX), so the first is read unasked.
        loop {
            let mut extension = Reader::new(extensions.take(der::SEQUENCE)?);
            let id = der::oid(extension.take(der::OID)?)?;
            let critical = match extension.optional(der::BOOLEAN)? {
                // DER leaves a default out, so an explicit FALSE is malformed.
                Some(value) if der::boolean(value)? => true,
                Some(_) => return Err(Error::Encoding),
                None => false,
            };
            let value = extension.take(der::OCTET_STRING)?;
            extension.end()?;
            *slots.next().ok_or(Error::Limit)? = id;
            earlier += 1;
            match id {
                BASIC_CONSTRAINTS => self.basic_constraints(value)?,
                KEY_USAGE => self.key_usage = Some(key_usage(value)?),
                EXTENDED_KEY_USAGE => self.extended_usage = Some(extended_usage(value)?),
                SUBJECT_ALT_NAME => {
                    let names = der::whole(value, der::SEQUENCE)?;
                    super::name::check_general_names(names)?;
                    self.alternative_names = Some(names);
                }
                NAME_CONSTRAINTS => {
                    self.constraints = Some(Constraints::parse(der::whole(value, der::SEQUENCE)?)?);
                }
                _ if critical => return Err(Error::Unsupported),
                _ => {}
            }
            if extensions.is_empty() {
                break;
            }
        }
        let seen = seen.get(..earlier).ok_or(Error::Limit)?;
        for (at, id) in seen.iter().enumerate() {
            if seen.iter().take(at).any(|other| other == id) {
                return Err(Error::Encoding);
            }
        }
        Ok(())
    }

    fn basic_constraints(&mut self, value: &[u8]) -> Result<(), Error> {
        let mut contents = Reader::new(der::whole(value, der::SEQUENCE)?);
        if let Some(value) = contents.optional(der::BOOLEAN)? {
            if !der::boolean(value)? {
                return Err(Error::Encoding);
            }
            self.authority = true;
        }
        if let Some(length) = contents.optional(der::INTEGER)? {
            // RFC 5280 4.2.1.9: only a CA's.
            if !self.authority {
                return Err(Error::Encoding);
            }
            self.path_length = Some(path_length(length)?);
        }
        contents.end()
    }

    /// The subject key, one of the kinds td takes.
    pub fn public_key(&self) -> Result<PublicKey<'a>, Error> {
        let (identifier, bits) = split_key(self.key)?;
        PublicKey::from_parts(identifier, bits)
    }

    pub fn not_before(&self) -> u64 {
        self.not_before
    }

    /// The last second the certificate is good for.
    pub fn not_after(&self) -> u64 {
        self.not_after
    }

    pub fn check_time(&self, now: u64) -> Result<(), Error> {
        if now < self.not_before {
            Err(Error::NotYetValid)
        } else if now > self.not_after {
            Err(Error::Expired)
        } else {
            Ok(())
        }
    }

    /// Whether `issuer` signed this certificate; names are not compared.
    pub fn check_signature(&self, issuer: &PublicKey<'_>) -> Result<(), Error> {
        issuer.verify(
            Algorithm::from_identifier(self.signature_algorithm)?,
            self.signed,
            self.signature,
        )
    }

    /// Whether the certificate may be a leaf for `purpose`: not a CA's, and
    /// any usage extension it carries allows signing a TLS handshake.
    pub fn check_leaf_usage(&self, purpose: Purpose) -> Result<(), Error> {
        let signs = self
            .key_usage
            .is_none_or(|bits| bits & DIGITAL_SIGNATURE != 0);
        if self.authority || !signs {
            return Err(Error::Usage);
        }
        ExtendedUsage::check(self.extended_usage, purpose)
    }

    /// Whether the certificate may sit above another on a path for `purpose`.
    pub fn check_authority_usage(&self, purpose: Purpose) -> Result<(), Error> {
        let signs = self.key_usage.is_none_or(|bits| bits & KEY_CERT_SIGN != 0);
        if !self.authority || !signs {
            return Err(Error::Usage);
        }
        ExtendedUsage::check(self.extended_usage, purpose)
    }

    /// Whether a subjectAltName entry is the server asked for. The subject's
    /// common name is never read.
    pub fn check_name(&self, name: &ServerName<'_>) -> Result<(), Error> {
        let mut names = Reader::new(self.alternative_names.ok_or(Error::Name)?);
        while !names.is_empty() {
            if name.matches(&names.any()?) {
                return Ok(());
            }
        }
        Err(Error::Name)
    }
}

/// What is read of a certificate a person named as an authority: its name, its
/// key and its limits.
pub(crate) struct Named<'a> {
    pub(crate) subject: &'a [u8],
    pub(crate) key: &'a [u8],
    pub(crate) constraints: Option<Constraints<'a>>,
    pub(crate) path_length: Option<u8>,
    pub(crate) extended_usage: Option<ExtendedUsage>,
    /// Whether basicConstraints was read, which may set no length.
    constrained: bool,
}

impl<'a> Named<'a> {
    /// Of any version, and with nothing said of what is not kept. A limit that
    /// cannot be read refuses it: it would be no limit.
    pub(crate) fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        let mut document = Reader::new(der::whole(bytes, der::SEQUENCE)?);
        let mut body = Reader::new(document.take(der::SEQUENCE)?);
        document.take(der::SEQUENCE)?;
        document.take(der::BIT_STRING)?;
        document.end()?;
        body.optional(EXPLICIT_0)?;
        body.take(der::INTEGER)?;
        // The signature's algorithm, the issuer and the dates.
        for _ in 0..3 {
            body.take(der::SEQUENCE)?;
        }
        let mut named = Self {
            subject: body.take(der::SEQUENCE)?,
            key: body.take(der::SEQUENCE)?,
            constraints: None,
            path_length: None,
            extended_usage: None,
            constrained: false,
        };
        for identifier in UNIQUE_IDS {
            body.optional(*identifier)?;
        }
        if let Some(extensions) = body.optional(EXPLICIT_3)? {
            let mut extensions = Reader::new(der::whole(extensions, der::SEQUENCE)?);
            while !extensions.is_empty() {
                named.extension(extensions.take(der::SEQUENCE)?)?;
            }
        }
        body.end()?;
        // Said of any end, it limits none.
        named.extended_usage = named.extended_usage.filter(|usage| !usage.any);
        Ok(named)
    }

    fn extension(&mut self, bytes: &'a [u8]) -> Result<(), Error> {
        let mut extension = Reader::new(bytes);
        let id = extension.take(der::OID)?;
        extension.optional(der::BOOLEAN)?;
        let value = extension.take(der::OCTET_STRING)?;
        extension.end()?;
        let again = match id {
            BASIC_CONSTRAINTS => {
                let mut contents = Reader::new(der::whole(value, der::SEQUENCE)?);
                contents.optional(der::BOOLEAN)?;
                let length = contents.optional(der::INTEGER)?;
                contents.end()?;
                self.path_length = length.map(path_length).transpose()?;
                core::mem::replace(&mut self.constrained, true)
            }
            EXTENDED_KEY_USAGE => {
                let usage = extended_usage(value)?;
                let again = self.extended_usage.is_some();
                self.extended_usage = Some(usage);
                again
            }
            NAME_CONSTRAINTS => {
                let names = Constraints::parse(der::whole(value, der::SEQUENCE)?)?;
                let again = self.constraints.is_some();
                self.constraints = Some(names);
                again
            }
            _ => false,
        };
        if again {
            return Err(Error::Encoding);
        }
        Ok(())
    }
}

/// A `pathLenConstraint`, never negative. No path here comes near 255
/// certificates, so more means that.
fn path_length(value: &[u8]) -> Result<u8, Error> {
    match der::integer(value)? {
        [first, ..] if first & 0x80 != 0 => Err(Error::Encoding),
        [length] => Ok(*length),
        _ => Ok(u8::MAX),
    }
}

/// A SubjectPublicKeyInfo's algorithm identifier and key bits.
pub(crate) fn split_key(key: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let mut key = Reader::new(key);
    let identifier = key.take(der::SEQUENCE)?;
    let bits = der::octets(key.take(der::BIT_STRING)?)?;
    key.end()?;
    Ok((identifier, bits))
}

/// The first nine named bits, the first in the highest place.
fn key_usage(value: &[u8]) -> Result<u16, Error> {
    let (bits, unused) = der::bit_string(der::whole(value, der::BIT_STRING)?)?;
    let (first, second) = match bits {
        [first] => (*first, 0),
        [first, second] => (*first, *second),
        _ => return Err(Error::Encoding),
    };
    // DER drops a named bit list's trailing zero bits, and RFC 5280 4.2.1.3
    // wants a bit set.
    let last = if bits.len() == 1 { first } else { second };
    if last.trailing_zeros() != u32::from(unused) || second & 0x7f != 0 {
        return Err(Error::Encoding);
    }
    Ok(u16::from_be_bytes([first, second]))
}

/// `anyExtendedKeyUsage` alone allows neither end in a peer's certificate.
fn extended_usage(value: &[u8]) -> Result<ExtendedUsage, Error> {
    let mut purposes = Reader::new(der::whole(value, der::SEQUENCE)?);
    let mut usage = ExtendedUsage::default();
    loop {
        match der::oid(purposes.take(der::OID)?)? {
            SERVER_AUTH => usage.server = true,
            CLIENT_AUTH => usage.client = true,
            ANY_USAGE => usage.any = true,
            _ => {}
        }
        if purposes.is_empty() {
            return Ok(usage);
        }
    }
}
