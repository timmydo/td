//! Parse process identity and classify supervisor containment without I/O.
/// What identifies a service's processes for the stop path.
///
/// Deliberately ONE of these, never a union. A unit td-svc put in its own
/// process group still sits in td-svc's SESSION, so matching either field would
/// select every other service and the supervisor's own parent. A unit that
/// `setsid()`s (a `tty=` greeter) leaves its group behind the moment it does,
/// and only the session still identifies the login tree once the shell starts
/// making job-control groups inside it.
///
/// The rule that ties them together: whichever is chosen must be one td-svc is
/// NOT itself in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Containment {
    /// This one process and nothing else.
    ///
    /// The answer for a `tty=` unit that has not `setsid()` yet: it inherited
    /// td-svc's process group AND session, so BOTH of those name the
    /// supervisor. Widening to either would make a request to stop one service
    /// a request to stop the machine.
    Process(i32),
    /// Every process in this process group. `kill(2)` can address it directly.
    Group(i32),
    /// Every process in this session. POSIX has no kill-by-session primitive,
    /// so membership is enumerated — the `killall5` shape.
    Session(i32),
    /// A console unit: the process td-svc spawned, PLUS every process whose
    /// controlling terminal is the device the unit named.
    ///
    /// The only containment that reaches a login tree, and it takes both halves.
    /// `/etc/tty-session` runs `getty` as a child, and getty opens with
    /// `setsid(2)` — td-init's applet, as busybox's did: "create new session
    /// and pgrp, lose controlling tty" — so `login` and the user's shell are in a
    /// session td-svc never created and cannot name from the pid it spawned.
    /// Group and session both stop at the wrapper.
    ///
    /// What survives that `setsid` is the terminal: getty re-acquires the same
    /// device with `TIOCSCTTY`, so it and everything it execs carry it in
    /// field 7. But the WRAPPER does not — td-svc opens the tty `O_NOCTTY`, so
    /// the direct child never acquires a controlling terminal and its own
    /// `tty_nr` stays 0 for its whole life. Verified by running the shipped
    /// binary against a real pty: the child's field 7 is 0. So the terminal
    /// alone misses the one process td-svc actually waits on, and the pid alone
    /// misses everything an operator can see. It is both or neither.
    ///
    /// `tty` is the device the running instance ACTUALLY got, read at spawn
    /// from the descriptor td-svc opened — not something read off the child,
    /// which never has it, and not the unit's `tty=` re-resolved later, which
    /// differs whenever the open fell back to `/dev/console`. `tty == 0` means "no controlling terminal" and is NEVER matched:
    /// it would select every daemon on the machine, td-svc included.
    ///
    /// This is the one variant with two members, and the "never a union" rule
    /// still holds where it was aimed: that rule forbids group-OR-session,
    /// because a unit td-svc grouped is still in td-svc's session, so either
    /// half would name the supervisor. Neither half here can: `leader` is a pid
    /// td-svc spawned, and `tty` is a device td-svc does not hold.
    Console { leader: i32, tty: i32 },
}

/// The five `/proc/<pid>/stat` fields this crate reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    /// Field 5. The process group a signal to `-pgid` would reach.
    pub pgrp: i32,
    /// Field 6. The session — what a `setsid()` child moves into.
    pub session: i32,
    /// Field 7. The controlling terminal as a packed dev_t, or 0 for none. The
    /// one identity a `setsid()` does not break, because the process that made
    /// the new session re-acquires the same terminal.
    pub tty_nr: i32,
    /// Field 22, in clock ticks since boot. Distinguishes a live pid from a
    /// recycled one; a pid alone cannot.
    pub starttime: u64,
    /// Field 3 is `Z`: exited, not yet reaped by its parent.
    ///
    /// A zombie still carries its pgrp and session, so it goes on matching a
    /// containment long after it stopped being a process in any useful sense.
    pub zombie: bool,
}

/// Parse the fields out of one `/proc/<pid>/stat`.
///
/// `comm` (field 2) is parenthesised and may contain spaces AND `)` — a
/// process can name itself `((evil) thing)`. Splitting the whole line on
/// whitespace therefore misaligns every later field, which is the classic bug
/// here. Everything after the LAST `)` is the fixed-width tail, whose first
/// entry is field 3, so field N lives at tail index N-3.
pub fn parse_stat(text: &str) -> Option<Stat> {
    let row = crate::stat_fields::split(text.as_bytes())?;
    let fields =
        crate::stat_fields::fields(core::str::from_utf8(row.tail).ok()?.split_whitespace());
    let zombie = fields.state? == "Z";
    let pgrp = fields.group?.parse().ok()?;
    let session = fields.session?.parse().ok()?;
    let tty_nr = fields.tty?.parse().ok()?;
    let starttime = fields.start_ticks?.parse().ok()?;
    Some(Stat {
        pgrp,
        session,
        tty_nr,
        starttime,
        zombie,
    })
}

/// Read the parent from a pinned status record. The command may be non-UTF-8.
pub fn parent_pid(stat: &[u8]) -> Option<i32> {
    let row = crate::stat_fields::split(stat)?;
    crate::stat_fields::fields(
        core::str::from_utf8(row.tail)
            .ok()?
            .split_ascii_whitespace(),
    )
    .parent?
    .parse()
    .ok()
}

pub fn classify(pid: i32, stat: &Stat) -> Containment {
    if stat.session == pid {
        Containment::Session(pid)
    } else if stat.pgrp == pid {
        // Its own group but not (yet) its own session — a `setpgid` without a
        // `setsid`. The group is safe precisely because it leads it.
        Containment::Group(pid)
    } else {
        // It leads neither, so both are inherited from td-svc.
        Containment::Process(pid)
    }
}

/// Is this process inside this containment? Split out from the scan so the
/// membership rule is testable without fabricating a `/proc`.
pub fn matches(mode: Containment, pid: i32, stat: &Stat) -> bool {
    // A zombie is not a member of anything. It has already exited, holds no
    // resources, and cannot be signalled into doing anything — it is waiting
    // for a `wait()` that is not td-svc's to make. Counting one keeps a stop
    // unfinished for as long as its parent takes to reap it, which for the
    // shell wrappers td-svc supervises is a race decided by the scheduler.
    if stat.zombie {
        return false;
    }
    match mode {
        Containment::Process(target) => pid == target,
        Containment::Group(pgid) => stat.pgrp == pgid,
        Containment::Session(sid) => stat.session == sid,
        // Device 0 is "no controlling terminal", so it is never matched: it
        // would select every daemon on the machine. The leader is still
        // reached, which is what makes a console unit stoppable before getty
        // has claimed the device at all.
        Containment::Console { leader, tty } => pid == leader || (tty != 0 && stat.tty_nr == tty),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn parent_read_ignores_binary_names_but_requires_a_number() {
        assert_eq!(parent_pid(b"27 (\xff) x) S 103 204"), Some(103));
        assert_eq!(parent_pid(b"27 (x) S -"), None);
    }
    #[test]
    fn a_group_or_session_must_be_led_by_the_target() {
        let stat = parse_stat(&stat_line("sh", 12, 13, 100)).unwrap();
        assert_eq!(classify(12, &stat), Containment::Group(12));
        assert_eq!(classify(13, &stat), Containment::Session(13));
        assert_eq!(classify(14, &stat), Containment::Process(14));
    }
    /// The shape the kernel actually writes: pid, `(comm)`, state, ppid, pgrp,
    /// session, tty_nr, ... with starttime 22nd.
    fn stat_line(comm: &str, pgrp: i32, session: i32, starttime: u64) -> String {
        stat_line_tty(comm, pgrp, session, 0, starttime)
    }

    fn stat_line_tty(comm: &str, pgrp: i32, session: i32, tty: i32, starttime: u64) -> String {
        stat_line_state(comm, "S", pgrp, session, tty, starttime)
    }

    fn stat_line_state(
        comm: &str,
        state: &str,
        pgrp: i32,
        session: i32,
        tty: i32,
        starttime: u64,
    ) -> String {
        let mut fields = vec![format!("7 ({comm}) {state} 1")];
        // Fields 5..=21, with pgrp, session and tty_nr in their real places.
        fields.push(format!("{pgrp}"));
        fields.push(format!("{session}"));
        fields.push(format!("{tty}"));
        for n in 8..=21 {
            fields.push(format!("{n}"));
        }
        fields.push(format!("{starttime}"));
        // A few trailing fields, as the real file has.
        fields.push("0 0 0".into());
        fields.join(" ")
    }

    /// A zombie keeps its pgrp and session, so it goes on matching a
    /// containment after it has stopped being a process in any useful sense.
    ///
    /// This decides a race the stop path would otherwise lose at random. A
    /// stopped shell wrapper leaves its `sleep` child briefly unreaped; if the
    /// scan runs first, the containment looks occupied, the unit does not reach
    /// `Stopped`, and whether a `stop` works at all comes down to how quickly
    /// something else called `wait()`.
    #[test]
    fn a_zombie_is_not_a_member_of_any_containment() {
        let stat = parse_stat(&stat_line_state("sleep", "Z", 42, 42, 1088, 9999)).unwrap();
        assert!(stat.zombie, "field 3 'Z' was not read as a zombie");
        for mode in [
            Containment::Process(7),
            Containment::Group(42),
            Containment::Session(42),
            Containment::Console {
                leader: 7,
                tty: 1088,
            },
        ] {
            assert!(
                !matches(mode, 7, &stat),
                "a zombie counted as a member of {mode:?}, so a stop waits on a \
                 process that has already exited"
            );
        }
        // The same line in any other state is a member, or the check above
        // would pass by matching nothing at all.
        let live = parse_stat(&stat_line_state("sleep", "S", 42, 42, 1088, 9999)).unwrap();
        assert!(!live.zombie);
        assert!(matches(Containment::Group(42), 7, &live));
    }

    #[test]
    fn an_ordinary_stat_yields_its_pgrp_session_and_starttime() {
        let stat = parse_stat(&stat_line("sshd", 42, 42, 9999)).unwrap();
        assert_eq!(
            stat,
            Stat {
                pgrp: 42,
                session: 42,
                tty_nr: 0,
                starttime: 9999,
                zombie: false,
            }
        );
    }

    /// The whole reason this parser splits after the LAST `)`. A process can
    /// name itself anything; `comm` is not escaped in the file. Splitting the
    /// line on whitespace shifts every field after it, so a hostile — or merely
    /// unlucky — name silently returns another process's numbers.
    #[test]
    fn a_comm_containing_spaces_and_parens_does_not_shift_the_fields() {
        for comm in [
            "evil ) proc",
            "((nested))",
            ") ) )",
            "with spaces",
            "tab\there",
        ] {
            let stat = parse_stat(&stat_line(comm, 7, 8, 1234)).unwrap();
            assert_eq!(
                stat,
                Stat {
                    pgrp: 7,
                    session: 8,
                    tty_nr: 0,
                    starttime: 1234,
                    zombie: false,
                },
                "comm {comm:?} shifted the fields"
            );
        }
    }

    /// Naive splitting is what this guards against — assert it really would
    /// have been wrong, so the test cannot pass for the wrong reason.
    #[test]
    fn naive_whitespace_splitting_would_have_been_wrong() {
        let line = stat_line("evil ) proc", 7, 8, 1234);
        let naive: Vec<&str> = line.split_whitespace().collect();
        // Field 5 by naive counting is not 7 — the comm added two words.
        assert_ne!(naive.get(4).and_then(|f| f.parse::<i32>().ok()), Some(7));
    }

    #[test]
    fn a_truncated_or_malformed_stat_is_none_rather_than_a_wrong_answer() {
        assert!(parse_stat("").is_none());
        assert!(parse_stat("7 (sh) S 1 2").is_none());
        assert!(parse_stat("no parens here at all").is_none());
        // Present but non-numeric where a number belongs.
        assert!(parse_stat("7 (sh) S 1 x 8 9").is_none());
    }

    #[test]
    fn a_starttime_of_zero_parses_rather_than_reading_as_absent() {
        let line = stat_line("sh", 1, 1, 0);
        assert_eq!(parse_stat(&line).unwrap().starttime, 0);
    }
}
