//! The relay's process: one account after another until it is told to stop.
use super::{attempt::Smarthost, Host, Relay, Turn};
use crate::{
    observability::{Kind, Protocol, RelayStep},
    ports::Error,
    smtp_receiving::Control,
};
use std::time::{Duration, Instant};

/// How often to look for something to send.
const POLL: Duration = Duration::from_secs(1);
/// How long to wait after a failure, most of all of the store.
const FAILED: Duration = Duration::from_secs(5);
/// How often to look for what need not be kept any longer.
const RETAIN: Duration = Duration::from_secs(600);

impl Relay<'_> {
    /// Work on the queues of `relays`, one for each account, until `control`
    /// is told to stop, or until another configuration is selected, which is
    /// [`Error::Forbidden`].
    pub fn run(relays: &[Self], host: &mut Host<'_>, control: &Control) -> Result<(), Error> {
        Self::work(relays, host, control)
    }

    pub(in crate::tddb) fn work<H: Smarthost>(
        relays: &[Self],
        host: &mut H,
        control: &Control,
    ) -> Result<(), Error> {
        let mut retained: Option<Instant> = None;
        while !control.stop_requested() {
            let (mut done, mut failed) = (false, false);
            for relay in relays {
                if control.stop_requested() {
                    return Ok(());
                }
                // One thing each, so that an account with much to send does
                // not keep the others waiting for all of it.
                let turn = relay.step(host);
                if let Some(failed) = host.failed() {
                    let kind = Kind::RelayConnectionFailed {
                        stage: failed.stage,
                        error: Some(failed.error),
                    };
                    control.log(kind, None, None);
                    if let Some(refused) = failed.refused {
                        control.log_tls(Protocol::Relay, refused, None);
                    }
                }
                match turn {
                    Ok(turn) => done |= turn == Turn::Done,
                    Err(Error::Forbidden) => return Err(Error::Forbidden),
                    Err(_) => failed = true,
                }
            }
            if retained.is_none_or(|at| at.elapsed() >= RETAIN) {
                let mut more = false;
                for relay in relays {
                    if control.stop_requested() {
                        return Ok(());
                    }
                    match relay.retain() {
                        Ok(turn) => more |= turn == Turn::Done,
                        Err(Error::Forbidden) => return Err(Error::Forbidden),
                        Err(_) => {
                            let stage = RelayStep::Retention;
                            control.log(Kind::RelayStepFailed { stage }, None, None);
                        }
                    }
                }
                if !more {
                    retained = Some(Instant::now());
                }
                done |= more;
            }
            if !done {
                control.pause(if failed { FAILED } else { POLL });
            }
        }
        Ok(())
    }
}
