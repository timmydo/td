//! What a run found, in words for the owner. What the other server says of
//! a message is quoted with everything escaped that is not plain text.
use crate::{
    copying::{self, Less},
    ports::Error,
};
use std::fmt::{self, Write};
use td_alloc::{Budget, BudgetError, BudgetString};

/// How long the text may get: some 60,000 messages. It is held in memory
/// while the run goes on, which takes no more for it than this, however long
/// a name there is. The numbers in it always count everything.
const MOST: usize = 8 << 20;
/// More than a whole report has: what it says of deletions, of folders and of
/// messages, and the numbers around that.
pub(super) const WHOLE: usize = 3 * MOST + (64 << 10);

/// Why a message or a folder is not as it is there.
#[derive(Clone, Copy)]
pub(super) enum Why {
    There(copying::Error),
    /// The other server says too much of it.
    Listed,
    /// There is no memory for it.
    Room,
    /// There was none for one of its folders, so its place is not here yet.
    Folder,
}

impl fmt::Display for Why {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        use copying::Error as There;
        let text = match self {
            Self::There(There::Gone) => "its bytes are not there",
            Self::There(There::Answer("length")) => {
                "it is longer than the 64 MiB that a message may have here"
            }
            Self::Listed => {
                "what the other server says of it is longer than the 1 MiB that is read of it"
            }
            Self::There(There::Answer("nothing")) => "it has no bytes there",
            Self::There(There::Fails | There::Answer("fails")) => {
                "the other server fails at it each time"
            }
            Self::There(There::Answer("message")) => {
                "the other server does not say where its bytes are"
            }
            Self::There(There::Answer("address")) => "the address of its bytes is wrong",
            Self::There(There::Answer("refused")) => {
                "the other server refuses to give its bytes, though the sign-in is good"
            }
            Self::There(_) => "the answer of the other server was not understood",
            Self::Room => "there was no memory for it",
            Self::Folder => "there was no memory for one of its folders",
        };
        out.write_str(text)
    }
}

impl fmt::Display for Less<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flag(flag) => write!(out, "the flag {flag:?}, which JMAP does not allow"),
            Self::Flags => out.write_str("its flags, which were not understood"),
            Self::Folder(id) => write!(
                out,
                "its place in the folder with the id {id:?}: there is none here for that"
            ),
            Self::Folders => out.write_str("its folders, of which none is here"),
            Self::Time => out.write_str(
                "its time, which was not understood: it has that of the message before it",
            ),
            Self::Thread => out.write_str("its thread, which was not understood"),
        }
    }
}

/// A number that may be unknown.
pub(super) struct Known(pub(super) Option<u64>);

impl fmt::Display for Known {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(number) => write!(out, "{number}"),
            None => out.write_str("an unknown number of"),
        }
    }
}

/// Write `more` behind `text`.
pub(super) fn write(text: &mut BudgetString, more: fmt::Arguments<'_>) -> Result<(), Error> {
    struct Writer<'a>(&'a mut BudgetString);
    impl Write for Writer<'_> {
        fn write_str(&mut self, part: &str) -> fmt::Result {
            self.0.try_push_str(part).map_err(|_| fmt::Error)
        }
    }
    Writer(text).write_fmt(more).map_err(|_| Error::Capacity)
}

/// The folder that a message is in, if it is in one.
pub(super) struct Place<'a>(pub(super) Option<&'a str>);

impl fmt::Display for Place<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.map_or(Ok(()), |name| write!(out, " in {name:?}"))
    }
}

/// The folder that a message comes into instead of its own.
pub(super) struct Near<'a>(pub(super) Option<&'a str>);

impl fmt::Display for Near<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(name) => write!(out, "{name:?}"),
            None => out.write_str("the inbox"),
        }
    }
}

/// The lines about single messages and folders.
pub(super) struct Report {
    /// Its room grows as [`Line`] says, and not beyond [`MOST`].
    text: BudgetString,
    /// How many more there are than have room.
    more: u64,
}

impl Report {
    pub(super) fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            text: BudgetString::new(budget)?,
            more: 0,
        })
    }
    pub(super) fn clear(&mut self) {
        self.text.clear();
        self.more = 0;
    }
    /// Add a line. No room for it is no fault of the copy.
    pub(super) fn line(&mut self, line: fmt::Arguments<'_>) {
        let before = self.text.len();
        if writeln!(Line(&mut self.text), "{line}").is_err() {
            self.text.truncate(before);
            self.more += 1;
        }
    }
}

/// Writes behind a report's text, as long as that has room.
struct Line<'t>(&'t mut BudgetString);

impl Write for Line<'_> {
    fn write_str(&mut self, part: &str) -> fmt::Result {
        let Self(text) = self;
        let needed = text.len() + part.len();
        if needed > MOST {
            return Err(fmt::Error);
        }
        let full = |_| fmt::Error;
        if needed > text.capacity() {
            let room = |bytes| td_alloc::BudgetString::with_capacity(text.budget(), bytes);
            let more = room((text.capacity() * 2).clamp(needed, MOST));
            let mut more = more.or_else(|_| room(needed)).map_err(full)?;
            more.push_str_within_capacity(text).map_err(full)?;
            **text = more;
        }
        text.push_str_within_capacity(part).map_err(full)
    }
}

impl fmt::Display for Report {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.text)?;
        if self.more > 0 {
            writeln!(out, "{} more lines have no room here", self.more)?;
        }
        Ok(())
    }
}
