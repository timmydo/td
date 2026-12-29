//! The issues a PR waits for: lines `After: #1001` in its own commits
//! (DESIGN.md, "Waiting for an issue").
use super::*;
use std::fmt;
use td_alloc::SmallText;

type Title = SmallText<{ issues::MAX_TITLE }>;

#[derive(Clone, Copy)]
enum On {
    /// One that is open.
    Open(u64, Title),
    /// A number that no issue ever had, which only another push mends.
    Unfiled(u64),
    /// More issues than a candidate may name, which only another push mends.
    Unread,
}

/// What a candidate waits for, in one place of its gate.
#[derive(Clone, Copy, Default)]
pub(super) struct Awaited {
    /// Its commits name some, whether or not those still hold it.
    pub(super) named: bool,
    on: Option<On>,
    /// How many more hold it.
    others: u64,
    /// One that it finishes itself, so that it waits for none to do it.
    own: Option<u64>,
}

impl Awaited {
    pub(super) const NONE: Self = Self {
        named: false,
        on: None,
        others: 0,
        own: None,
    };

    /// Before it is `read`, which only one that names some needs.
    pub(super) fn unread(named: bool) -> Self {
        Self {
            named,
            ..Self::NONE
        }
    }

    /// Whether it cannot land by itself yet. The landing transaction decides
    /// the same again.
    pub(super) fn holds(&self) -> bool {
        self.on.is_some()
    }

    /// How those that a candidate's commits name stand now.
    pub(super) fn read(db: &mut Db<'_>, ticket: &[u8; 32]) -> Result<Self, Failure> {
        let key = [Arg::Value(Bytes(ticket))];
        let mut read = Self {
            named: true,
            ..Self::NONE
        };
        let mut count = 0u64;
        db.query("waited_issues", &key, |r| {
            let n = number(&r, 0)?;
            if stack::flag(&r, 1)? {
                read.own = read.own.or(Some(n));
                return Ok(());
            }
            let on = match (n, stack::flag(&r, 2)?, stack::flag(&r, 3)?) {
                (0, ..) => On::Unread,
                (_, true, _) => On::Open(n, Title::new()),
                (_, _, true) => return Ok(()),
                _ => On::Unfiled(n),
            };
            count = count.saturating_add(1);
            // What only its author can mend is told first.
            if matches!(
                (&read.on, &on),
                (None, _) | (Some(On::Open(..)), On::Unfiled(_))
            ) {
                read.on = Some(on);
            }
            Ok(())
        })?;
        read.others = count.saturating_sub(1);
        if let Some(On::Open(n, title)) = &mut read.on {
            db.query("waited_titles", &key, |r| {
                if number(&r, 0)? == *n {
                    *title = SmallText::copy(text(&r, 1)?).ok_or_else(invalid)?;
                }
                Ok(())
            })?;
        }
        Ok(read)
    }

    /// The first open one and how many more there are, if nothing has to be
    /// mended.
    pub(super) fn open(&self) -> Option<(u64, &str, More)> {
        match &self.on {
            Some(On::Open(n, title)) => Some((*n, title.as_str(), More(self.others))),
            _ => None,
        }
    }

    pub(super) fn own(&self) -> Option<Own> {
        self.own.map(Own)
    }

    /// What is due, as a part of a sentence.
    pub(super) fn part(&self) -> Option<&'static str> {
        self.on.as_ref().map(|on| match on {
            On::Open(..) => "an issue to be closed",
            On::Unfiled(_) | On::Unread => "a push that names the right issue to wait for",
        })
    }
}

pub(super) struct More(u64);

impl fmt::Display for More {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            0 => Ok(()),
            1 => f.write_str(" and 1 other issue"),
            n => write!(f, " and {n} other issues"),
        }
    }
}

/// For a terminal, and with `#` as the middle of a line. Nothing if it does
/// not wait. A title has no control characters.
impl fmt::Display for Awaited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(on) = &self.on else {
            return Ok(());
        };
        f.write_str(if f.alternate() { "w" } else { "W" })?;
        match on {
            On::Open(n, title) => write!(
                f,
                "aits for #{n} \"{}\"{}",
                title.as_str(),
                More(self.others)
            ),
            On::Unfiled(n) => write!(
                f,
                "aits for #{n}, but there is no such issue: push a message that names the right one"
            ),
            On::Unread => write!(
                f,
                "aits: its commits name more than {} issues, so not every \"After:\" line was read. \
                 Push messages that name fewer",
                issues::MAX_NAMED
            ),
        }
    }
}

/// An issue that a PR both waits for and finishes.
pub(super) struct Own(pub(super) u64);

impl fmt::Display for Own {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.0;
        write!(
            f,
            "\"After: #{n}\" has no effect, as this PR finishes #{n} itself"
        )
    }
}
