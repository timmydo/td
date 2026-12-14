//! Consumer-side scheduling for the bounded control worker.
use td_alloc::Reservations;
use td_encoding::control::{worker::CONNECTIONS, OwnedFrame, Result};
use td_std::string::String;

/// Discard at most one queue's worth of expired jobs per poll. Never
/// inspect the next item once this turn's receive allowance is gone.
pub fn next_live<J, E>(
    mut receive: impl FnMut() -> core::result::Result<Option<J>, E>,
    mut live: impl FnMut(&J) -> bool,
) -> core::result::Result<Option<J>, E> {
    for _ in 0..CONNECTIONS {
        let Some(job) = receive()? else { break };
        if live(&job) {
            return Ok(Some(job));
        }
    }
    Ok(None)
}

/// A consumer may apply a change while its client disconnects. Recheck
/// after dispatch before retaining or validating the reply.
pub fn respond_in(
    admission: &dyn Reservations,
    mut live: impl FnMut() -> bool,
    dispatch: impl FnOnce() -> String,
    queue: impl FnOnce(OwnedFrame) -> bool,
) -> Result<bool> {
    if !live() {
        return Ok(false);
    }
    let payload = dispatch();
    if !live() {
        return Ok(false);
    }
    Ok(queue(OwnedFrame::take_in(admission, payload.into_bytes())?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_alloc::Alloc;
    use td_encoding::control::{Error, MAX_FRAME};

    #[test]
    fn poll_stops_before_the_next_arrival_or_disconnect() {
        let mut expired = 0;
        let mut receive = || {
            expired += 1;
            if expired <= CONNECTIONS {
                Ok(Some(0))
            } else {
                Err("stopped")
            }
        };
        assert_eq!(next_live(&mut receive, |_| false), Ok(None));
        assert_eq!(next_live(receive, |_| false), Err("stopped"));
        let mut arrivals = [Some(0), Some(1), None, Some(2)].into_iter();
        let mut poll = || next_live(|| Ok::<_, ()>(arrivals.next().flatten()), |&job| job != 0);
        assert_eq!(poll(), Ok(Some(1)));
        assert_eq!(poll(), Ok(None));
        assert_eq!(poll(), Ok(Some(2)));
    }

    #[test]
    fn expired_dispatch_never_queues_or_validates_a_reply() {
        let mut called = 0;
        let mut queued = 0;
        for first in [false, true] {
            let mut checks = [first, false].into_iter();
            assert_eq!(
                respond_in(
                    &Alloc::new(0),
                    || checks.next().unwrap_or(false),
                    || {
                        called += 1;
                        String::new()
                    },
                    |_| {
                        queued += 1;
                        true
                    }
                ),
                Ok(false)
            );
        }
        assert_eq!((called, queued), (1, 0));
    }

    #[test]
    fn reply_admission_precedes_queueing() {
        let mut queued = 0;
        let mut queue = |frame: OwnedFrame| {
            queued += 1;
            assert_eq!(frame.payload(), b"ok");
            false
        };
        let large = || {
            let mut text = String::with_capacity(MAX_FRAME + 1);
            text.push_str("ok");
            text
        };
        assert_eq!(
            respond_in(&Alloc::new(0), || true, large, &mut queue),
            Err(Error::Limit)
        );
        assert_eq!(
            respond_in(&Alloc::new(0), || true, || "ok".into(), queue),
            Ok(false)
        );
        assert_eq!(queued, 1);
    }
}
