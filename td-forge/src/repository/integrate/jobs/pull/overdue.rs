//! A clean check of main that waited too long for an idle machine
//! (WARM-CHECKS.md, "The clean check"): it has the machine to itself, and
//! the forge gives this builder's full slots nothing meanwhile.
use super::*;

/// Between two words to the forge, which takes one for true for 90 seconds.
const TOLD: u32 = 30;
/// Longer than a check takes. What is left then is no running job.
const DRAIN: Duration = Duration::from_secs(5 * 60 * 60);

/// Waits until `alone`, but not longer than `drain`, and then runs `check`.
/// It calls `said` at once and then every `TOLD` ticks, and ends when not
/// `enabled`. None if that was before the check began.
fn run(
    (alone, enabled): (impl Fn() -> bool, impl Fn() -> bool),
    said: impl Fn(),
    (tick, drain): (Duration, Duration),
    stop: &AtomicBool,
    check: impl FnOnce() -> Result<(), Failure> + Send,
) -> Option<Result<(), Failure>> {
    let mut ticks = 0u32;
    let mut wait = || {
        if ticks.is_multiple_of(TOLD) {
            said();
        }
        ticks = ticks.wrapping_add(1);
        std::thread::sleep(tick);
        enabled()
    };
    let started = Instant::now();
    loop {
        if !wait() {
            return None;
        }
        if alone() || started.elapsed() >= drain {
            break;
        }
    }
    let result = std::thread::scope(|scope| {
        let running = std::thread::Builder::new().spawn_scoped(scope, check)?;
        while !running.is_finished() {
            if !wait() {
                stop.store(true, Ordering::Release);
            }
        }
        std::thread::ScopedJoinHandle::join(running)
            .unwrap_or_else(|_| Err(io::Error::other("the clean check panicked").into()))
    });
    Some(result)
}

/// Before a slot asks for work: tells the forge what the last clean check
/// found, if it does not know, and runs one that is overdue. Whatever fails
/// here keeps no slot from its work. True if one had the machine, or waited
/// for it: what the slot knew before is old.
pub(super) fn turn(
    config: &ready::Config,
    (suite, transport): (&[u8; 32], &[OsString]),
    connection: &mut Connection,
) -> bool {
    if !config.cleans() {
        return false;
    }
    let after = connection.clean_after;
    let due = after.is_none_or(|time| Instant::now() >= time) && config.clean_overdue();
    let Ok(Some(lock)) = config.clean_lock() else {
        return false;
    };
    let mut ran = false;
    if due {
        let mode = connection.mode;
        let enabled = || mode.enabled().unwrap_or(false);
        // Only a disabled worker sets this one.
        let stop = AtomicBool::new(false);
        let begun = AtomicBool::new(false);
        let ready = config
            .clean_ready()
            .and_then(|()| Ok(config.clean_untold(&lock)?));
        let done = match ready {
            Err(e) => Some(Err(e)),
            Ok(()) => {
                ran = true;
                mode.event(Event::Blocked("clean"));
                let off = config.clean_off();
                let said = || {
                    let mut buf = [0; ready::FINDING_LIMIT];
                    let text = config.clean_runs(begun.load(Ordering::Acquire), off, &mut buf);
                    if let Ok(text) = text {
                        tell_clean(suite, transport, text, || !enabled());
                    }
                };
                let ticks = (Duration::from_secs(1), DRAIN);
                let check = || config.clean(&lock, Some(&begun), &stop);
                run((|| mode.alone(), enabled), said, ticks, &stop, check)
            }
        };
        if let Some(Err(e)) = done.filter(|_| !stop.load(Ordering::Acquire)) {
            connection.clean_after = Instant::now().checked_add(idle::AGAIN);
            idle::failed(Some(&e));
        }
    }
    let tell = |text: &str| tell_clean(suite, transport, text, || false);
    if let Err(e) = config.clean_tell(&lock, tell) {
        let _ = writeln!(
            io::stderr().lock(),
            "td-forge: the clean check's note was not kept: {e}"
        );
    }
    ran
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::atomic::AtomicU32;

    const TICK: Duration = Duration::from_millis(1);

    #[test]
    fn it_waits_for_the_running_jobs_and_no_longer() {
        let looks = Cell::new(0);
        let stop = AtomicBool::new(false);
        let third = || {
            looks.set(looks.get() + 1);
            looks.get() == 3
        };
        let said = Cell::new(0);
        let say = || said.set(said.get() + 1);
        let long = (TICK, Duration::from_secs(60));
        let done = run((third, || true), say, long, &stop, || Ok(()));
        assert!(matches!(done, Some(Ok(()))));
        assert_eq!((looks.get(), said.get()), (3, 1));
        // A marker that nobody clears does not hold it up for ever.
        let short = (TICK, Duration::from_millis(5));
        let looks = Cell::new(0);
        let never = || {
            looks.set(looks.get() + 1);
            assert!(looks.get() < 1000);
            false
        };
        let stop = AtomicBool::new(false);
        let done = run(
            (never, || true),
            || {},
            short,
            &stop,
            || Err(invalid().into()),
        );
        assert!(matches!(done, Some(Err(_))));
        // One that failed is no stopped one.
        assert!(!stop.load(Ordering::Acquire));
    }

    #[test]
    fn it_says_again_that_it_runs() {
        let said = AtomicU32::new(0);
        let stop = AtomicBool::new(false);
        let long = (TICK, Duration::from_secs(60));
        // It runs until it was said twice, however slow the machine is.
        let check = || {
            let deadline = Instant::now() + Duration::from_secs(60);
            while said.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
                std::thread::sleep(TICK);
            }
            Ok(())
        };
        let say = || {
            said.fetch_add(1, Ordering::AcqRel);
        };
        assert!(run((|| true, || true), say, long, &stop, check).is_some());
        assert!(said.load(Ordering::Acquire) >= 2);
    }

    #[test]
    fn a_disabled_worker_ends_it() {
        let long = (TICK, Duration::from_secs(60));
        let stop = AtomicBool::new(false);
        let done = run((|| false, || false), || {}, long, &stop, || Ok(()));
        assert!(done.is_none());
        let ended = AtomicBool::new(false);
        let ticks = Cell::new(0);
        let enabled = || {
            ticks.set(ticks.get() + 1);
            ticks.get() < 5
        };
        let check = || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(TICK);
            }
            ended.store(Instant::now() < deadline, Ordering::Release);
            Err(invalid().into())
        };
        let done = run((|| true, enabled), || {}, long, &stop, check);
        assert!(ended.load(Ordering::Acquire));
        assert!(matches!(done, Some(Err(_))));
    }
}
