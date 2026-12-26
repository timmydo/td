//! What a handshake holds apart from its state, so that a state can be spent
//! while an error still finds the keys its alert goes out under.
use super::codec::Writer;
use super::connection::{alert, Alert, Failure, MAX_QUIET};
use super::joiner::Joiner;
use super::message::FINISHED;
use super::prf::MasterSecret;
use super::record::{self, Kind, Opener, Sealer, COMPATIBILITY, HEADER, MAX_CONTENT};
use super::schedule::Transcript;
use super::signature::Side;
use super::suite::Version;
use super::Error;

/// Which version the peer speaks, and what it sent before that was known.
pub(crate) struct Spoken {
    /// `None` while it may be either.
    version: Option<Version>,
    /// Whether a ChangeCipherSpec was let by as TLS 1.3 has it.
    changed: bool,
    /// The first warning let by as TLS 1.2 has it.
    warned: Option<u8>,
}

impl Spoken {
    /// The peer's hello says so, and with it what was meant by the records that
    /// came before.
    pub(crate) fn decide(&mut self, version: Version) -> Result<(), Error> {
        self.version = Some(version);
        match (version, self.warned) {
            (Version::Tls13, Some(code)) => Err(Error::Alert(code)),
            // Before this side has a key it may come in TLS 1.3 alone.
            (Version::Tls12, _) if self.changed => Err(Error::Unexpected),
            _ => Ok(()),
        }
    }
}

pub(crate) struct Wire<S> {
    pub(crate) joiner: Joiner<S>,
    pub(crate) spoken: Spoken,
    pub(crate) opener: Option<Opener>,
    /// What opens the peer's records from its ChangeCipherSpec on.
    pub(crate) next: Option<Opener>,
    pub(crate) sealer: Option<Sealer>,
    /// Whether the ChangeCipherSpec that goes before a TLS 1.3 client's first
    /// protected record is still to be sent.
    pub(crate) unannounced: bool,
    /// Whether the peer may yet send an alert in the clear though this side
    /// has keys: a client that refuses the ServerHello has none.
    hears_plain: bool,
    quiet: u8,
    /// Whether the message in the joiner is the last of its record.
    pub(crate) last: bool,
    /// How much of the caller's output this call has filled.
    pub(crate) written: usize,
    #[cfg(test)]
    pub(crate) fail_after: Option<usize>,
}

impl<S: AsRef<[u8]> + AsMut<[u8]>> Wire<S> {
    /// `version` is the peer's, if only one will do.
    pub(crate) fn new(storage: S, side: Side, version: Option<Version>) -> Self {
        Self {
            joiner: Joiner::new(storage),
            spoken: Spoken {
                version,
                changed: false,
                warned: None,
            },
            opener: None,
            next: None,
            sealer: None,
            unannounced: false,
            hears_plain: matches!(side, Side::Server),
            quiet: 0,
            last: false,
            written: 0,
            #[cfg(test)]
            fail_after: None,
        }
    }

    /// The failure that ends the handshake. Its alert can be the first record
    /// this side protects, which a middlebox lets by no more than another.
    pub(crate) fn failure(&mut self, error: Error, out: &mut [u8]) -> Failure {
        let before = match self.unannounced && error.alert().is_some() {
            true => record::compatibility(out).unwrap_or(0),
            false => 0,
        };
        let rest = out.get_mut(before..).unwrap_or_default();
        let mut failure = Failure::new(error, self.sealer.as_mut(), rest);
        failure.written += before;
        failure
    }

    /// Asked of a message after which the keys change or this side speaks: no
    /// other may share its record.
    pub(crate) fn must_end(&self) -> Result<(), Error> {
        self.last.then_some(()).ok_or(Error::Unexpected)
    }

    /// The handshake bytes of one whole record, opened where it lies, or none
    /// for a record that says nothing.
    pub(crate) fn open<'r>(&mut self, record: &'r mut [u8]) -> Result<&'r [u8], Error> {
        self.written = 0;
        let (outer, header, body) = record::split(record)?;
        let may_be_sealed = outer == Kind::Application
            || self.spoken.version == Some(Version::Tls12) && self.opener.is_some();
        if !may_be_sealed && body.len() > MAX_CONTENT {
            return Err(Error::Overflow);
        }
        let (kind, content) = match (outer, &mut self.opener) {
            _ if self.spoken.version == Some(Version::Tls12) => {
                match self.open_tls12(outer, header, body)? {
                    Some(opened) => opened,
                    None => return Ok(&[]),
                }
            }
            (Kind::Application, Some(opener)) => {
                self.hears_plain = false;
                opener.open(outer, &header, body)?
            }
            (Kind::Handshake | Kind::Alert, None) | (Kind::ChangeCipherSpec, _) => (outer, body),
            // It has no proof of its sender, so all it can do is end this.
            (Kind::Alert, Some(_)) if self.hears_plain => {
                alert(body, self.spoken.version)?;
                return Err(Error::Closed);
            }
            _ => return Err(Error::Unexpected),
        };
        if kind == Kind::Handshake {
            if content.is_empty() {
                return Err(Error::Unexpected);
            }
            return Ok(content);
        }
        if !self.joiner.is_idle() {
            return Err(Error::Unexpected);
        }
        let spoken = &mut self.spoken;
        match kind {
            Kind::ChangeCipherSpec if *content == *COMPATIBILITY => spoken.changed = true,
            Kind::Alert => match alert(content, spoken.version)? {
                Alert::Nothing => {}
                Alert::Close => return Err(Error::Closed),
                Alert::Doubtful(code) => spoken.warned = spoken.warned.or(Some(code)),
            },
            _ => return Err(Error::Unexpected),
        }
        self.quiet += 1;
        if self.quiet > MAX_QUIET {
            return Err(Error::Limit);
        }
        Ok(&[])
    }

    /// The kind and content of a TLS 1.2 record, or none for the one that says
    /// the peer's key is in use. That comes once, when this side has the key
    /// too: taken any earlier, it would have let others choose the keys
    /// (CVE-2014-0224). No message is half read then, as the last one ended
    /// its record.
    fn open_tls12<'r>(
        &mut self,
        outer: Kind,
        header: [u8; HEADER],
        body: &'r mut [u8],
    ) -> Result<Option<(Kind, &'r mut [u8])>, Error> {
        match (outer, &mut self.opener) {
            (Kind::ChangeCipherSpec, None) if *body == *COMPATIBILITY => {
                self.opener = Some(self.next.take().ok_or(Error::Unexpected)?);
                Ok(None)
            }
            (Kind::Handshake, None) if self.next.is_none() => Ok(Some((outer, body))),
            (Kind::Alert, None) => Ok(Some((outer, body))),
            (_, Some(opener)) => opener.open(outer, &header, body).map(Some),
            _ => Err(Error::Unexpected),
        }
    }

    /// One more record behind those already in `out`.
    pub(crate) fn emit(
        &mut self,
        out: &mut [u8],
        record: impl FnOnce(&mut [u8]) -> Result<usize, Error>,
    ) -> Result<(), Error> {
        self.written += record(out.get_mut(self.written..).ok_or(Error::Buffer)?)?;
        Ok(())
    }

    /// This side's TLS 1.3 Finished, over everything before it.
    pub(crate) fn finished(
        &mut self,
        transcript: &mut Transcript,
        out: &mut [u8],
    ) -> Result<(), Error> {
        let sealer = self.sealer.as_ref().ok_or(Error::Unexpected)?;
        let verify = sealer.finished(&transcript.digest()?)?;
        self.say(transcript, out, |w| {
            w.bytes(&[FINISHED])?;
            w.run24(|w| w.bytes(verify.as_bytes()))
        })
    }

    /// The same in TLS 1.2.
    pub(crate) fn finished_tls12(
        &mut self,
        transcript: &mut Transcript,
        master: &MasterSecret,
        side: Side,
        out: &mut [u8],
    ) -> Result<(), Error> {
        let verify = master.finished(side, &transcript.digest()?);
        let said = self.say(transcript, out, |w| {
            w.bytes(&[FINISHED])?;
            w.run24(|w| w.bytes(&verify))
        });
        if said.is_err() {
            // The ChangeCipherSpec is lost with it: the peer knows of no key.
            self.sealer = None;
        }
        said
    }

    /// Say one handshake message, in the clear before there are keys, and add
    /// it to the transcript. It is made in the storage, whose own message is
    /// done with.
    pub(crate) fn say(
        &mut self,
        transcript: &mut Transcript,
        out: &mut [u8],
        fill: impl FnOnce(&mut Writer<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        #[cfg(test)]
        if let Some(left) = &mut self.fail_after {
            *left = left.checked_sub(1).ok_or(Error::Limit)?;
        }
        let (storage, sealer) = (self.joiner.room(), &mut self.sealer);
        let mut writer = Writer::new(storage);
        fill(&mut writer)?;
        let length = writer.len();
        let message = storage.get(..length).ok_or(Error::Buffer)?;
        transcript.update(message);
        for part in message.chunks(MAX_CONTENT) {
            let out = out.get_mut(self.written..).ok_or(Error::Buffer)?;
            self.written += match sealer {
                Some(sealer) => sealer.seal(Kind::Handshake, part, out)?,
                None => record::plain(Kind::Handshake, 3, part, out)?,
            };
        }
        Ok(())
    }
}
