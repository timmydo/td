//! What a handshake holds apart from its state, so that a state can be spent
//! while an error still finds the keys its alert goes out under.
use super::codec::Writer;
use super::connection::{alert, MAX_QUIET};
use super::joiner::Joiner;
use super::message::FINISHED;
use super::record::{self, Kind, Opener, Sealer, COMPATIBILITY, MAX_CONTENT};
use super::schedule::Transcript;
use super::Error;

pub(crate) struct Wire<S> {
    pub(crate) joiner: Joiner<S>,
    pub(crate) opener: Option<Opener>,
    pub(crate) sealer: Option<Sealer>,
    /// Whether the peer may yet send an alert in the clear though this side
    /// has keys: a client that refuses the ServerHello has none.
    hears_plain: bool,
    quiet: u8,
    /// How much of the caller's output this call has filled.
    pub(crate) written: usize,
    #[cfg(test)]
    pub(crate) fail_after: Option<usize>,
}

impl<S: AsRef<[u8]> + AsMut<[u8]>> Wire<S> {
    pub(crate) fn new(storage: S, hears_plain: bool) -> Self {
        Self {
            joiner: Joiner::new(storage),
            opener: None,
            sealer: None,
            hears_plain,
            quiet: 0,
            written: 0,
            #[cfg(test)]
            fail_after: None,
        }
    }

    /// The handshake bytes of one whole record, opened where it lies, or none
    /// for a record that says nothing.
    pub(crate) fn open<'r>(&mut self, record: &'r mut [u8]) -> Result<&'r [u8], Error> {
        self.written = 0;
        let (outer, header, body) = record::split(record)?;
        let (kind, content) = match (outer, &mut self.opener) {
            (Kind::Application, Some(opener)) => {
                self.hears_plain = false;
                opener.open(&header, body)?
            }
            (Kind::Handshake | Kind::Alert, None) | (Kind::ChangeCipherSpec, _) => (outer, body),
            // It has no proof of its sender, so all it can do is end this.
            (Kind::Alert, Some(_)) if self.hears_plain => {
                alert(body)?;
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
        match kind {
            Kind::ChangeCipherSpec if *content == *COMPATIBILITY => {}
            Kind::Alert if alert(content)? => return Err(Error::Closed),
            Kind::Alert => {}
            _ => return Err(Error::Unexpected),
        }
        self.quiet += 1;
        if self.quiet > MAX_QUIET {
            return Err(Error::Limit);
        }
        Ok(&[])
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

    /// This side's Finished, over everything before it.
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
