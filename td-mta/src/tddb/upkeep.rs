//! The work nobody waits for: filling the search index.
use super::{Pass, Service};
use crate::{ports::Error, smtp_receiving::Control};
use std::time::{Duration, Instant};
use td_crypto::SystemEntropy;

/// How long one text may take.
const TEXT: Duration = Duration::from_secs(60);
/// How long to wait for new messages after a pass, and after a failure.
const REST: Duration = Duration::from_secs(30);

impl Service<'_> {
    /// Add every message to the search index soon after it is stored, until
    /// `control` is told to stop or another configuration is selected, which
    /// is [`Error::Forbidden`].
    pub fn upkeep(&self, control: &Control) -> Result<(), Error> {
        self.upkeep_after(REST, control)
    }

    /// The same with a wait of `rest`, which only a test sets lower.
    pub(super) fn upkeep_after(&self, rest: Duration, control: &Control) -> Result<(), Error> {
        let mut entropy = SystemEntropy::try_new()?;
        let mut pass = Pass::default();
        while !control.stop_requested() {
            match self.index_next(&mut pass, Instant::now() + TEXT, &mut entropy) {
                Ok(true) => continue,
                Ok(false) => pass = Pass::default(),
                Err(Error::Forbidden) => return Err(Error::Forbidden),
                // The pass goes on behind the text that failed, which the
                // next one tries again.
                Err(_) => {}
            }
            control.pause(rest);
        }
        Ok(())
    }
}
