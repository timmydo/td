//! What is new of an issue: DESIGN.md, "News of an agent's branches".
use super::*;
use crate::repository::issues::Refused;
use td_alloc::SmallText;

type Topic = SmallText<211>;

/// The store lists 32 landings from a generation on, so one step back takes as
/// many generations.
const STEP: u64 = 32;
/// Who waits hears of a landing within a minute or so, when it is among the
/// newest. For an older one the commit alone is told, so that this question
/// costs no more as main grows.
const STEPS: usize = 4;

enum How {
    /// By the commit on main and, if it is a late landing, that PR.
    Landed(SmallText<64>, Option<Topic>),
    By(SmallText<64>),
    /// So long ago that the list dropped it.
    Dropped,
}

enum State {
    /// Its text and area as one word, and its claim or whether one ran out.
    Open(Word, Option<Topic>, bool),
    Closed(u64, How),
}

/// One issue, as one snapshot saw it.
pub(super) struct Issue {
    number: u64,
    /// Only whether it is closed is asked for.
    end: bool,
    state: State,
}

fn small<const N: usize>(row: &Row<'_>, i: usize) -> Result<SmallText<N>, Failure> {
    Ok(SmallText::copy(text(row, i)?).ok_or_else(invalid)?)
}

/// The PR whose landing closed an issue by this commit.
fn landing(db: &mut Db<'_>, number: u64, commit: &str) -> Result<Option<Topic>, Failure> {
    let mut last = 0;
    db.query("last_landing", &[], |r| {
        last = self::number(&r, 0)?;
        Ok(())
    })?;
    for _ in 0..STEPS {
        let mut landed = [None; STEP as usize];
        let mut slots = landed.iter_mut();
        let after = last.saturating_sub(STEP);
        db.query("landed_after", &[Arg::Value(Uint(after))], |r| {
            if self::number(&r, 0)? <= last {
                let slot = slots.next().ok_or_else(invalid)?;
                *slot = Some((bytes::<32>(&r, 1)?, small(&r, 2)?));
            }
            Ok(())
        })?;
        for (ticket, topic) in landed.iter().rev().flatten() {
            let mut found = false;
            db.query("landing_issues", &[Arg::Value(Bytes(ticket))], |r| {
                found |= self::number(&r, 0)? == number && text(&r, 1)? == commit;
                Ok(())
            })?;
            if found {
                return Ok(Some(*topic));
            }
        }
        if after == 0 {
            break;
        }
        last = after;
    }
    Ok(None)
}

/// Whether one was filed after this number, which then was given out too.
fn passed(db: &mut Db<'_>, number: u64) -> Result<bool, Failure> {
    let mut passed = false;
    let stale = issues::stale(db)?;
    let newest = [Arg::Value(Value::Time(i64::MAX)), Arg::Value(Uint(0))];
    for (query, args) in [("issues", &[stale][..]), ("issues_closed", &newest)] {
        db.query(query, args, |r| {
            passed |= self::number(&r, 0)? > number;
            Ok::<_, Failure>(())
        })?;
    }
    Ok(passed)
}

impl Issue {
    pub(super) fn read(
        db: &mut Db<'_>,
        epoch: &[u8; 16],
        number: u64,
        end: bool,
    ) -> Result<Self, Failure> {
        let mut state = None;
        let args = [Arg::Value(Uint(number)), issues::stale(db)?];
        db.query("issue", &args, |r| {
            state = Some(if issues::flag(&r, 1)? {
                let parts = [text(&r, 3)?, text(&r, 4)?, text(&r, 5)?];
                let claim = Some(small(&r, 12)?).filter(|c: &Topic| !c.as_str().is_empty());
                let ran_out = claim.is_none() && !text(&r, 13)?.is_empty();
                State::Open(Word::text(epoch, number, parts)?, claim, ran_out)
            } else {
                let how = match text(&r, 7)? {
                    "" => How::By(small(&r, 10)?),
                    _ => How::Landed(small(&r, 7)?, None),
                };
                State::Closed(self::number(&r, 0)?, how)
            });
            Ok(())
        })?;
        match &mut state {
            Some(State::Closed(_, How::Landed(commit, topic))) => {
                *topic = landing(db, number, commit.as_str())?;
            }
            None if number > 1000 && passed(db, number)? => {
                state = Some(State::Closed(0, How::Dropped));
            }
            _ => {}
        }
        let state = state.ok_or(Refused::Missing)?;
        Ok(Self { number, end, state })
    }
}

impl<A: Reservations, W: Write> Teller<'_, A, W> {
    pub(super) fn issue(&mut self, issue: &Issue) -> Result<(), Failure> {
        let n = issue.number;
        let closed = self.word(format_args!("issue {n} closed"))?;
        let was_closed = self.known.contains(&closed);
        let (text, claim, ran_out) = match &issue.state {
            State::Closed(version, how) => {
                let mut new = self.note(closed)?;
                // It may have been opened and closed again between two
                // questions.
                if *version > 0 {
                    new |= self.note(self.word(format_args!("issue {n} closed {version}"))?)?;
                }
                if !new {
                    return Ok(());
                }
                return Ok(match how {
                    How::Landed(commit, topic) => {
                        write!(self.out, "#{n}: closed by the landing of ")?;
                        if let Some(topic) = topic {
                            write!(self.out, "{} as ", short(topic.as_str()))?;
                        }
                        writeln!(self.out, "{}", commit.as_str())?
                    }
                    How::By(who) => writeln!(
                        self.out,
                        "#{n}: closed by {}, not by a landing",
                        who.as_str()
                    )?,
                    How::Dropped => writeln!(self.out, "#{n}: closed; the list no longer has it")?,
                });
            }
            State::Open(text, claim, ran_out) => (*text, claim.as_ref(), *ran_out),
        };
        let claim = claim.map_or("", |c| short(c.as_str()));
        if was_closed {
            // The mark loses the word, so this is told once too.
            self.told = true;
            writeln!(self.out, "#{n}: opened again")?;
        }
        if issue.end {
            // A mark is never empty, or there would be none to go on from.
            if was_closed {
                self.keep(self.word(format_args!("issue {n} open"))?)?;
            }
            return Ok(());
        }
        let seen = self.keep(self.word(format_args!("issue {n}"))?)?;
        let same = self.keep(text)?;
        let held = self.keep(self.word(format_args!("issue {n} claim {claim}"))?)?;
        if was_closed || !seen {
            // Told of what changes from here on.
            self.fresh = true;
            return Ok(());
        }
        if !same {
            self.told = true;
            writeln!(self.out, "#{n}: its text or area changed")?;
        }
        if !held {
            self.told = true;
            match claim {
                "" if ran_out => writeln!(self.out, "#{n}: its claim ran out")?,
                "" => writeln!(self.out, "#{n}: its claim was released")?,
                claim => writeln!(self.out, "#{n}: claimed by {claim}")?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    /// The store's clock decides, so no client test can wait for this.
    #[test]
    fn a_claim_that_ran_out_is_told_from_a_released_one() {
        let epoch = [0; 16];
        let words = |claim| {
            let word = |what| Word::of(&epoch, what).ok().unwrap();
            vec![
                word(format_args!("issue 1001")),
                Word::text(&epoch, 1001, ["other", "One", ""]).ok().unwrap(),
                word(format_args!("issue 1001 claim {claim}")),
            ]
        };
        for (ran_out, says) in [
            (true, "#1001: its claim ran out\n"),
            (false, "#1001: its claim was released\n"),
        ] {
            let mut teller = Teller {
                admission: &td_alloc::Alloc::UNLIMITED,
                epoch,
                known: words("work/a"),
                mark: Vec::new(),
                told: false,
                fresh: false,
                out: Vec::new(),
            };
            let [_, text, _] = words("")[..] else {
                panic!()
            };
            let state = State::Open(text, None, ran_out);
            let issue = Issue {
                number: 1001,
                end: false,
                state,
            };
            teller.issue(&issue).ok().unwrap();
            assert_eq!(String::from_utf8(teller.out).unwrap(), says);
            assert!(teller.told && teller.mark == words(""));
        }
    }

    #[test]
    fn a_word_is_a_branch_or_an_issue() {
        let parse = |word| Asked::parse(word).ok();
        for (word, want) in [
            ("issue=1001", (1001, false)),
            ("#1001", (1001, false)),
            ("end=#1001", (1001, true)),
            ("end=issue=1001", (1001, true)),
        ] {
            let Some(Asked::Issue(number, end)) = parse(word) else {
                panic!("{word}")
            };
            assert_eq!((number, end), want, "{word}");
        }
        for (word, name, of) in [
            ("work/a", "work/a", Of::All),
            ("1001", "1001", Of::All),
            ("#a", "#a", Of::All),
            ("refs/heads/#1", "refs/heads/#1", Of::All),
            ("push=work/a", "work/a", Of::Pushes),
            ("end=work/a", "work/a", Of::End),
        ] {
            let Some(Asked::Branch(got, asked)) = parse(word) else {
                panic!("{word}")
            };
            assert!(got == name && asked == of, "{word}");
        }
        for word in ["issue=", "issue=x", "issue=01", "#01", "end=issue=+1"] {
            assert!(parse(word).is_none(), "{word}");
        }
    }
}
