//! The relay's process: turn after turn until it is told to stop.
use super::{attempt::Smarthost, Host, Relay, Turn};
use crate::{observability::Kind, ports::Error, smtp_receiving::Control};
use std::time::Duration;

/// How often to look for something to send.
const POLL: Duration = Duration::from_secs(1);
/// How long to wait after a failure, most of all of the store.
const FAILED: Duration = Duration::from_secs(5);

impl Relay<'_> {
    /// Work on the queue until `control` is told to stop, or until another
    /// configuration is selected, which is [`Error::Forbidden`].
    pub fn run(&self, host: &mut Host<'_>, control: &Control) -> Result<(), Error> {
        self.work(host, control)
    }

    pub(in crate::tddb) fn work<H: Smarthost>(
        &self,
        host: &mut H,
        control: &Control,
    ) -> Result<(), Error> {
        while !control.stop_requested() {
            let turn = self.step(host);
            if let Some(failed) = host.failed() {
                let kind = Kind::RelayConnectionFailed {
                    stage: failed.stage,
                    error: Some(failed.error),
                };
                control.log(kind, None, None);
            }
            let wait = match turn {
                Ok(Turn::Done) => continue,
                Ok(Turn::Idle | Turn::Busy) => POLL,
                Err(Error::Forbidden) => return Err(Error::Forbidden),
                Err(_) => FAILED,
            };
            control.pause(wait);
        }
        Ok(())
    }
}
