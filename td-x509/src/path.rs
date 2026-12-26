//! Path building and validation (RFC 5280 6.1, without policies or
//! revocation) from a leaf, through certificates its sender presented in any
//! order, to a trust anchor the caller already holds.
use super::certificate::{split_key, Certificate, ExtendedUsage, Named, Purpose};
use super::constraints::{Constraints, Work};
use super::roots::ROOTS;
use super::{Error, PublicKey, Reader, ServerName};

/// How many of the certificates a peer presents are looked at, its leaf
/// included.
pub const MAX_CERTIFICATES: usize = 8;

/// What one validation may cost, since the peer chooses its certificates:
/// issuers tried, signatures checked, and names held to a constraint.
const MAX_ISSUERS: u32 = 128;
const MAX_SIGNATURES: u32 = 24;
const MAX_COMPARISONS: u32 = 100_000;

/// The longest a public server certificate has been let live since 2020-09.
const LONGEST_LEAF: u64 = 398 * 86_400;

/// A name and key the caller trusts to issue, with any limits on it. Its own
/// certificate's dates and signature are not looked at.
#[derive(Clone, Copy, Debug)]
pub struct Anchor<'a> {
    subject: &'a [u8],
    key: &'a [u8],
    constraints: Option<Constraints<'a>>,
    path_length: Option<u8>,
    extended_usage: Option<ExtendedUsage>,
    distrust_after: Option<u64>,
}

impl<'a> Anchor<'a> {
    /// From a certificate that a person or their configuration names as an
    /// authority. That is what trusts it, so it may be of any version, call
    /// itself no CA, or hold what is unknown here: a server's own can be named
    /// for that server. Its limits hold, and one whose usage names neither end
    /// anchors no path. One whose key td takes no signature from is
    /// `Unsupported`.
    pub fn from_named(der: &'a [u8]) -> Result<Self, Error> {
        let anchor = Self::read(der)?;
        anchor.public_key()?.check()?;
        Ok(anchor)
    }

    /// The same but for that check of its key, too dear for every step of a
    /// search. There a bad key verifies nothing.
    fn read(der: &'a [u8]) -> Result<Self, Error> {
        let named = Named::parse(der)?;
        let anchor = Self {
            subject: named.subject,
            key: named.key,
            constraints: named.constraints,
            path_length: named.path_length,
            extended_usage: named.extended_usage,
            distrust_after: None,
        };
        anchor.public_key()?;
        Ok(anchor)
    }

    /// From a CA's own certificate, held to all a CA's on a path is but its
    /// dates: for a list others are to trust. One for neither servers nor
    /// clients is refused, as is one whose key td takes no signature from; one
    /// for either alone anchors only those.
    pub fn from_certificate(der: &'a [u8]) -> Result<Self, Error> {
        let certificate = Certificate::parse(der)?;
        certificate.public_key()?.check()?;
        certificate
            .check_authority_usage(Purpose::Server)
            .or_else(|_| certificate.check_authority_usage(Purpose::Client))?;
        Ok(Self {
            subject: certificate.subject,
            key: certificate.key,
            constraints: certificate.constraints,
            path_length: certificate.path_length,
            extended_usage: certificate.extended_usage,
            distrust_after: None,
        })
    }

    /// From the contents, without their outer tags, of a subject Name, a
    /// SubjectPublicKeyInfo and a NameConstraints, and how many CAs may come
    /// below: a compiled-in root's form.
    pub fn from_parts(
        subject: &'a [u8],
        key: &'a [u8],
        constraints: Option<&'a [u8]>,
        path_length: Option<u8>,
    ) -> Result<Self, Error> {
        let anchor = Self::unchecked(subject, key, constraints, path_length)?;
        anchor.public_key()?.check()?;
        Ok(anchor)
    }

    /// The same but for that check of its key.
    fn unchecked(
        subject: &'a [u8],
        key: &'a [u8],
        constraints: Option<&'a [u8]>,
        path_length: Option<u8>,
    ) -> Result<Self, Error> {
        if subject.is_empty() {
            return Err(Error::Encoding);
        }
        Ok(Self {
            subject,
            key,
            constraints: constraints.map(Constraints::parse).transpose()?,
            path_length,
            extended_usage: None,
            distrust_after: None,
        })
    }

    /// The same, but not for a leaf issued after this second, nor for any once
    /// every leaf issued by then has ended: a date it gave a later leaf falsely
    /// serves it no longer than that.
    pub fn distrusted_after(self, last: u64) -> Self {
        Self {
            distrust_after: Some(last),
            ..self
        }
    }

    /// The contents of the subject Name this anchor issues under.
    pub fn subject(&self) -> &'a [u8] {
        self.subject
    }

    /// The contents of its SubjectPublicKeyInfo.
    pub fn key(&self) -> &'a [u8] {
        self.key
    }

    /// How many CAs may come below it.
    pub fn path_length(&self) -> Option<u8> {
        self.path_length
    }

    /// The last second a leaf it is trusted for may be issued in.
    pub fn distrust_after(&self) -> Option<u64> {
        self.distrust_after
    }

    fn check_issue(&self, leaf: &Certificate<'_>, now: u64) -> Result<(), Error> {
        match self.distrust_after {
            Some(last) if leaf.not_before() > last || now > last.saturating_add(LONGEST_LEAF) => {
                Err(Error::Untrusted)
            }
            _ => Ok(()),
        }
    }

    /// Whether the names it issues for, or their uses, are limited.
    pub fn is_limited(&self) -> bool {
        self.constraints.is_some() || self.extended_usage.is_some()
    }

    fn public_key(&self) -> Result<PublicKey<'a>, Error> {
        let (identifier, bits) = split_key(self.key)?;
        PublicKey::from_parts(identifier, bits)
    }
}

/// The authorities a path may end at.
#[derive(Clone, Copy, Debug)]
pub enum Anchors<'a> {
    Listed(&'a [Anchor<'a>]),
    /// Those a person named, their certificates in DER, end to end, for a
    /// program that keeps them: an `Anchor` borrows, so none can be kept beside
    /// its certificate. They are read again at each step of a search. One that
    /// `Anchor::from_named` refuses anchors no path, and what is no DER
    /// ends the list; `check` tells of both.
    Certificates(&'a [u8]),
}

impl<'a> Anchors<'a> {
    /// Whether every one of them can be used, for a program to ask when it
    /// loads them.
    pub fn check(self) -> Result<(), Error> {
        let Self::Certificates(der) = self else {
            return Ok(());
        };
        let mut der = Reader::new(der);
        while !der.is_empty() {
            Anchor::from_named(der.any()?.encoded)?;
        }
        Ok(())
    }

    fn iter(self) -> impl Iterator<Item = Anchor<'a>> {
        let (listed, der) = match self {
            Self::Listed(listed) => (listed, &[][..]),
            Self::Certificates(der) => (&[][..], der),
        };
        let mut der = Reader::new(der);
        let read = core::iter::from_fn(move || der.any().ok());
        let read = read.filter_map(|der| Anchor::read(der.encoded).ok());
        listed.iter().copied().chain(read)
    }
}

/// What `Anchor::from_parts` takes, in the table of public roots.
pub(super) struct Root {
    pub(super) subject: &'static [u8],
    pub(super) key: &'static [u8],
    pub(super) constraints: Option<&'static [u8]>,
    pub(super) path_length: Option<u8>,
    pub(super) distrust_after: Option<u64>,
}

/// The roots Mozilla trusts for servers, as of `BUNDLE`. A test checks their
/// keys, which is too dear for each program that starts.
pub fn public_roots() -> impl Iterator<Item = Result<Anchor<'static>, Error>> {
    ROOTS.iter().map(|root| {
        let anchor = Anchor::unchecked(root.subject, root.key, root.constraints, root.path_length)?;
        Ok(match root.distrust_after {
            Some(last) => anchor.distrusted_after(last),
            None => anchor,
        })
    })
}

/// The certificates a peer presented, leaf first and the rest in any order:
/// the first `MAX_CERTIFICATES` of them.
#[derive(Clone, Copy, Debug)]
pub struct Chain<'a> {
    leaf: Certificate<'a>,
    /// One that does not parse is `None`: servers send certificates no path
    /// needs, and one that a path does need is then missing from it.
    others: [Option<Certificate<'a>>; MAX_CERTIFICATES - 1],
}

/// Proof that `Chain::verify_server` or `verify_client` took this leaf: the
/// only way to one, so a key in hand here is a certified one.
#[derive(Clone, Copy, Debug)]
pub struct VerifiedLeaf<'a> {
    key: PublicKey<'a>,
}

impl<'a> VerifiedLeaf<'a> {
    pub fn public_key(&self) -> &PublicKey<'a> {
        &self.key
    }
}

impl<'a> Chain<'a> {
    pub fn parse(certificates: impl IntoIterator<Item = &'a [u8]>) -> Result<Self, Error> {
        let mut certificates = certificates.into_iter();
        let leaf = Certificate::parse(certificates.next().ok_or(Error::Untrusted)?)?;
        let mut others = [None; MAX_CERTIFICATES - 1];
        for (slot, der) in others.iter_mut().zip(certificates) {
            *slot = Certificate::parse(der).ok();
        }
        Ok(Self { leaf, others })
    }

    pub fn leaf(&self) -> &Certificate<'a> {
        &self.leaf
    }

    /// Validate the leaf as the server `name` at `now`, seconds since 1970.
    pub fn verify_server(
        &self,
        anchors: Anchors<'_>,
        name: &ServerName<'_>,
        now: u64,
    ) -> Result<VerifiedLeaf<'a>, Error> {
        self.verify(anchors, Purpose::Server, Some(name), now)
    }

    /// Validate the leaf as a client; whose it is stays the caller's question.
    pub fn verify_client(&self, anchors: Anchors<'_>, now: u64) -> Result<VerifiedLeaf<'a>, Error> {
        self.verify(anchors, Purpose::Client, None, now)
    }

    fn verify(
        &self,
        anchors: Anchors<'_>,
        purpose: Purpose,
        name: Option<&ServerName<'_>>,
        now: u64,
    ) -> Result<VerifiedLeaf<'a>, Error> {
        let key = self.leaf.public_key()?;
        key.check()?;
        self.leaf.check_time(now)?;
        self.leaf.check_leaf_usage(purpose)?;
        let mut search = Search {
            chain: self,
            anchors,
            purpose,
            now,
            issuers: MAX_ISSUERS,
            signatures: MAX_SIGNATURES,
            comparisons: Work(MAX_COMPARISONS),
            worst: Error::Untrusted,
        };
        let mut path = Path {
            above: [None; MAX_CERTIFICATES - 1],
            length: 0,
        };
        if !search.reach(&mut path)? {
            return Err(search.worst);
        }
        // Last, so that a name error means the certificate is otherwise good.
        if let Some(name) = name {
            self.leaf.check_name(name)?;
        }
        Ok(VerifiedLeaf { key })
    }
}

/// Indices into `Chain::others`, from the leaf's issuer up.
struct Path {
    above: [Option<usize>; MAX_CERTIFICATES - 1],
    length: usize,
}

struct Search<'s, 'a> {
    chain: &'s Chain<'a>,
    anchors: Anchors<'s>,
    purpose: Purpose,
    now: u64,
    issuers: u32,
    signatures: u32,
    comparisons: Work,
    /// The most telling reason a branch failed.
    worst: Error,
}

impl<'a> Search<'_, 'a> {
    /// Whether some path from `path`'s top reaches an anchor and validates.
    /// `Err` is only a spent limit, which ends the search. The recursion is as
    /// deep as the path, so at most `MAX_CERTIFICATES`.
    fn reach(&mut self, path: &mut Path) -> Result<bool, Error> {
        let Some(top) = certificates(self.chain, path).last() else {
            return Ok(false);
        };
        let anchors = self.anchors;
        for anchor in anchors.iter().filter(|anchor| anchor.subject == top.issuer) {
            self.issuer()?;
            let taken = ExtendedUsage::check(anchor.extended_usage, self.purpose)
                .and_then(|()| anchor.check_issue(&self.chain.leaf, self.now))
                .and_then(|()| self.check_above(path, anchor.path_length, anchor.constraints))
                .and_then(|()| self.check_signatures(path, &anchor));
            if self.took(taken)? {
                return Ok(true);
            }
        }
        for (index, candidate) in self.chain.others.iter().enumerate() {
            let Some(candidate) = candidate else { continue };
            if candidate.subject != top.issuer || path.above.contains(&Some(index)) {
                continue;
            }
            self.issuer()?;
            let taken = candidate
                .check_authority_usage(self.purpose)
                .and_then(|()| candidate.check_time(self.now))
                .and_then(|()| {
                    self.check_above(path, candidate.path_length, candidate.constraints)
                });
            if !self.took(taken)? {
                continue;
            }
            let at = path.length;
            // Full only when every presented certificate is already on it.
            let Some(slot) = path.above.get_mut(at) else {
                continue;
            };
            *slot = Some(index);
            path.length += 1;
            let reached = self.reach(path)?;
            path.length = at;
            if let Some(slot) = path.above.get_mut(at) {
                *slot = None;
            }
            if reached {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn issuer(&mut self) -> Result<(), Error> {
        self.issuers = self.issuers.checked_sub(1).ok_or(Error::Limit)?;
        Ok(())
    }

    /// A branch's failure is noted and the search goes on, but for a limit.
    fn took(&mut self, result: Result<(), Error>) -> Result<bool, Error> {
        match result {
            Ok(()) => Ok(true),
            Err(Error::Limit) => Err(Error::Limit),
            Err(error) => {
                self.worst = self.worst.max(error);
                Ok(false)
            }
        }
    }

    /// What an issuer over `path` limits: the CAs under it, and every name.
    fn check_above(
        &mut self,
        path: &Path,
        path_length: Option<u8>,
        constraints: Option<Constraints<'_>>,
    ) -> Result<(), Error> {
        if let Some(limit) = path_length {
            if path.length > usize::from(limit) {
                return Err(Error::Usage);
            }
        }
        if let Some(constraints) = constraints {
            for certificate in certificates(self.chain, path) {
                constraints.check(&certificate, &mut self.comparisons)?;
            }
        }
        Ok(())
    }

    /// Every signature on a whole path, the anchor's first, so that a key is
    /// used only once something above it has vouched for it.
    fn check_signatures(&mut self, path: &Path, anchor: &Anchor<'_>) -> Result<(), Error> {
        let mut issuer = anchor.public_key()?;
        for certificate in certificates(self.chain, path).rev() {
            self.signatures = self.signatures.checked_sub(1).ok_or(Error::Limit)?;
            certificate.check_signature(&issuer)?;
            issuer = certificate.public_key()?;
        }
        Ok(())
    }
}

/// The path so far, the leaf first.
fn certificates<'c, 'a>(
    chain: &'c Chain<'a>,
    path: &'c Path,
) -> impl DoubleEndedIterator<Item = Certificate<'a>> + use<'c, 'a> {
    core::iter::once(chain.leaf).chain(
        path.above
            .iter()
            .take(path.length)
            .filter_map(|index| chain.others.get((*index)?).copied().flatten()),
    )
}
