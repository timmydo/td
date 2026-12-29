//! The work nobody waits for: filling the search index and forgetting an
//! account's oldest changes.
use super::{forget, Pass, Service};
use crate::{ports::Error, smtp_receiving::Control};
use std::time::{Duration, Instant};
use td_crypto::SystemEntropy;
use td_mta_schema::write::Role;

/// How long one text, or one step of forgetting, may take.
const STEP: Duration = Duration::from_secs(60);
/// How long finding out why it failed may take.
const LOOK: Duration = Duration::from_secs(10);

impl Service<'_> {
    /// Add every message to the search index soon after it is stored, and
    /// hold the history of changes to its length, until `control` is told to
    /// stop or the clock is no longer `usable`, or until another
    /// configuration is selected or the store is another one, which is
    /// [`Error::Forbidden`]. `rest` is how long to wait for new messages
    /// after a pass, and after a failure.
    pub(super) fn upkeep(
        &self,
        rest: Duration,
        usable: &dyn Fn() -> bool,
        control: &Control,
    ) -> Result<(), Error> {
        let mut entropy = SystemEntropy::try_new()?;
        let mut pass = Pass::default();
        while !control.stop_requested() && usable() {
            match self.index_next(&mut pass, Instant::now() + STEP, &mut entropy) {
                Ok(true) => continue,
                Ok(false) => pass = Pass::default(),
                Err(error) if self.ends(error, &mut entropy) => return Err(Error::Forbidden),
                // The pass goes on behind the text that failed, which the
                // next one tries again.
                Err(_) => {}
            }
            while !control.stop_requested() && usable() {
                let job = Instant::now() + STEP;
                match self.forget_next(forget::KEPT, forget::TOGETHER, job, &mut entropy) {
                    Ok(true) => {}
                    Err(error) if self.ends(error, &mut entropy) => {
                        return Err(Error::Forbidden);
                    }
                    // A failed step is tried again after the rest.
                    Ok(false) | Err(_) => break,
                }
            }
            control.pause(rest);
        }
        Ok(())
    }

    /// Whether `error` came because this is over.
    fn ends(&self, error: Error, entropy: &mut SystemEntropy) -> bool {
        let mut superseded = || {
            let mut db = self.connect(Role::Upkeep, Instant::now() + LOOK, entropy)?;
            self.superseded(&mut db)
        };
        error == Error::Forbidden || superseded() == Ok(true)
    }
}
