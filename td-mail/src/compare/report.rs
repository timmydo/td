//! What is the same in two accounts, what is not, and what of that has an
//! explanation.

use super::notes::{full, Hex, Sum};
use super::read::{Account, Message, Places, NOWHERE};
use super::{Plain, ALLOC};
use crate::jmap::types::Mailbox;
use std::cmp::Ordering;
use std::io::{self, Write};
use td_primitives::sha::{Digest, Sha256};

/// The folders of one account, and the one that each lies in.
struct Tree<'a> {
    folders: &'a [Mailbox],
    around: Vec<Option<usize>>,
}

impl<'a> Tree<'a> {
    fn new(folders: &'a [Mailbox]) -> io::Result<Self> {
        let places = Places::new(folders).map_err(full)?;
        let mut around = td_alloc::with_capacity_in(&ALLOC, folders.len()).map_err(full)?;
        for folder in folders {
            let id = folder.parent_id.as_deref();
            let place = id.and_then(|id| places.of(id));
            td_alloc::push_in(&ALLOC, &mut around, place).map_err(full)?;
        }
        Ok(Self { folders, around })
    }

    /// The folder and those that it lies in, the outermost first.
    fn path(&self, at: usize) -> io::Result<String> {
        let mut chain = Vec::new();
        let mut next = Some(at);
        while let Some(folder) = next.and_then(|at| self.folders.get(at)) {
            // Folders that lie in each other have no outermost one.
            if chain.len() == self.folders.len() {
                break;
            }
            td_alloc::push_in(&ALLOC, &mut chain, folder.name.as_str()).map_err(full)?;
            next = next.and_then(|at| self.around.get(at).copied().flatten());
        }
        let mut path = String::new();
        for name in chain.iter().rev() {
            let between = if path.is_empty() { "" } else { "/" };
            td_alloc::write_fmt_in(&ALLOC, &mut path, format_args!("{between}{}", Plain(name)))
                .map_err(full)?;
        }
        Ok(path)
    }
}

/// Finds for each folder there the one here.
struct Partners<'a> {
    old: &'a Tree<'a>,
    new: &'a Tree<'a>,
    /// Those there, by the one that they lie in.
    inside: Vec<(Option<usize>, usize)>,
    /// Those here that have no role, by the one that they lie in and the name.
    /// One that has a role is only that of the same role.
    names: Vec<(Option<usize>, &'a str, usize)>,
    /// For each there the one here.
    there: Vec<Option<usize>>,
    /// Which of those here have one.
    taken: Vec<bool>,
}

impl<'a> Partners<'a> {
    /// What tells most goes first: the role, the name in the same place, the
    /// name with a number, and then where the messages are.
    fn find(old: &'a Tree<'a>, new: &'a Tree<'a>, mail: [&Account<'_>; 2]) -> io::Result<Self> {
        let (mut inside, mut names) = (Vec::new(), Vec::new());
        for (at, around) in old.around.iter().enumerate() {
            td_alloc::push_in(&ALLOC, &mut inside, (*around, at)).map_err(full)?;
        }
        for (at, (folder, around)) in new.folders.iter().zip(&new.around).enumerate() {
            if folder.role.is_none() {
                let name = (*around, folder.name.as_str(), at);
                td_alloc::push_in(&ALLOC, &mut names, name).map_err(full)?;
            }
        }
        inside.sort_unstable();
        names.sort_unstable();
        let mut all = Self {
            old,
            new,
            inside,
            names,
            there: td_alloc::filled_vec(&ALLOC, old.folders.len(), None).map_err(full)?,
            taken: td_alloc::filled_vec(&ALLOC, new.folders.len(), false).map_err(full)?,
        };
        all.by_role();
        all.by_name(None, None)?;
        for at in 0..old.folders.len() {
            if let Some(partner) = all.partner(at) {
                all.by_name(Some(at), Some(partner))?;
            }
        }
        all.by_messages(mail)?;
        Ok(all)
    }

    fn partner(&self, at: usize) -> Option<usize> {
        self.there.get(at).copied().flatten()
    }

    fn free(&self, at: usize) -> bool {
        self.taken.get(at) == Some(&false)
    }

    fn pair(&mut self, at: usize, partner: usize) {
        if let (Some(there), Some(taken)) = (self.there.get_mut(at), self.taken.get_mut(partner)) {
            (*there, *taken) = (Some(partner), true);
        }
    }

    fn by_role(&mut self) {
        for (at, folder) in self.old.folders.iter().enumerate() {
            let same =
                |(at, other): &(usize, &Mailbox)| other.role == folder.role && self.free(*at);
            let mut others = self.new.folders.iter().enumerate();
            let role = folder.role.as_ref();
            if let Some((partner, _)) = role.and_then(|_| others.find(same)) {
                self.pair(at, partner);
            }
        }
    }

    /// The folders in one there among those in its partner here, and so on
    /// inside each pair that is found.
    fn by_name(&mut self, around: Option<usize>, partner: Option<usize>) -> io::Result<()> {
        let mut next = Vec::new();
        td_alloc::push_in(&ALLOC, &mut next, (around, partner)).map_err(full)?;
        while let Some((around, partner)) = next.pop() {
            let first = self.inside.partition_point(|(one, _)| *one < around);
            for number in [false, true] {
                let mut place = first;
                while let Some((_, at)) = self.inside.get(place).filter(|(one, _)| *one == around) {
                    let at = *at;
                    place += 1;
                    if self.partner(at).is_some() {
                        continue;
                    }
                    if let Some(found) = self.named(at, partner, number) {
                        self.pair(at, found);
                        td_alloc::push_in(&ALLOC, &mut next, (Some(at), Some(found)))
                            .map_err(full)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The first here in `around` that has the name of the one there, or that
    /// and a number.
    fn named(&self, at: usize, around: Option<usize>, number: bool) -> Option<usize> {
        let name = self.old.folders.get(at)?.name.as_str();
        let first = (self.names).partition_point(|(one, other, _)| (*one, *other) < (around, name));
        let digits = |number: &str| number.bytes().all(|digit| digit.is_ascii_digit());
        let numbered = |other: &str| {
            let number = other.strip_prefix(name);
            let number = number.and_then(|rest| rest.strip_prefix(" (")?.strip_suffix(')'));
            number.is_some_and(|number| !number.is_empty() && digits(number))
        };
        let begins = |other: &str| {
            if number {
                other.starts_with(name)
            } else {
                other == name
            }
        };
        (self.names.get(first..)?.iter())
            .take_while(|(one, other, _)| *one == around && begins(other))
            .filter(|(_, other, at)| self.free(*at) && (!number || numbered(other)))
            .map(|(_, _, at)| *at)
            .min()
    }

    /// The one here in which most of its messages are, by time and size.
    fn by_messages(&mut self, [old, new]: [&Account<'_>; 2]) -> io::Result<()> {
        fn key(message: &Message) -> (&str, u64) {
            (message.received.as_str(), message.size)
        }
        let mut lies = Vec::new();
        for message in &old.messages {
            for at in &message.folders {
                if self.there.get(*at) == Some(&None) {
                    td_alloc::push_in(&ALLOC, &mut lies, (*at, message)).map_err(full)?;
                }
            }
        }
        if lies.is_empty() {
            return Ok(());
        }
        lies.sort_unstable_by(|(a, one), (b, other)| (a, key(one)).cmp(&(b, key(other))));
        let mut here = td_alloc::with_capacity_in(&ALLOC, new.messages.len()).map_err(full)?;
        for message in &new.messages {
            td_alloc::push_in(&ALLOC, &mut here, message).map_err(full)?;
        }
        here.sort_unstable_by(|a, b| key(a).cmp(&key(b)));
        // How many of the messages of one folder there are in each here.
        let mut counts = td_alloc::filled_vec(&ALLOC, new.folders.len(), 0usize).map_err(full)?;
        // The same of those that are alike.
        let mut alike = td_alloc::filled_vec(&ALLOC, new.folders.len(), 0usize).map_err(full)?;
        for lies in lies.chunk_by(|a, b| a.0 == b.0) {
            let Some((at, _)) = lies.first() else {
                continue;
            };
            // One in a folder that was paired just now may have its own.
            if self.partner(*at).is_some() {
                continue;
            }
            counts.fill(0);
            for lies in lies.chunk_by(|a, b| key(a.1) == key(b.1)) {
                let Some((_, message)) = lies.first() else {
                    continue;
                };
                let first = here.partition_point(|here| key(here) < key(message));
                let same = here.get(first..).unwrap_or_default();
                let inside = || {
                    let same = same.iter();
                    let same = same.take_while(|here| key(here) == key(message));
                    same.flat_map(|same| &same.folders)
                };
                for other in inside() {
                    if let (Some(count), Some(alike)) =
                        (counts.get_mut(*other), alike.get_mut(*other))
                    {
                        // No more than there are to be found.
                        *count += usize::from(*alike < lies.len());
                        *alike += 1;
                    }
                }
                for other in inside() {
                    if let Some(alike) = alike.get_mut(*other) {
                        *alike = 0;
                    }
                }
            }
            let plain = |at: usize| {
                self.new
                    .folders
                    .get(at)
                    .is_some_and(|one| one.role.is_none())
            };
            let most = (counts.iter().enumerate())
                .filter(|(at, count)| **count > 0 && self.free(*at) && plain(*at))
                .max_by_key(|(_, count)| **count);
            if let Some((partner, _)) = most {
                self.pair(*at, partner);
                self.by_name(Some(*at), Some(partner))?;
            }
        }
        Ok(())
    }
}

/// The folders of both accounts under common numbers: each pair has one, and
/// so has each folder without a partner.
struct Folders {
    /// By number.
    all: Vec<[Option<usize>; 2]>,
}

impl Folders {
    fn new(old: &Tree<'_>, new: &Tree<'_>, mail: [&Account<'_>; 2]) -> io::Result<Self> {
        let partners = Partners::find(old, new, mail)?;
        let mut all = Vec::new();
        let pairs = partners.there.iter().enumerate();
        let pairs = pairs.map(|(at, partner)| [Some(at), *partner]);
        let alone = partners.taken.iter().enumerate();
        let alone = alone.filter(|(_, taken)| !**taken);
        for pair in pairs.chain(alone.map(|(at, _)| [None, Some(at)])) {
            td_alloc::push_in(&ALLOC, &mut all, pair).map_err(full)?;
        }
        Ok(Self { all })
    }

    fn number(&self, side: usize, at: usize) -> usize {
        let is = |pair: &[Option<usize>; 2]| pair.get(side).copied().flatten() == Some(at);
        self.all.iter().position(is).unwrap_or(NOWHERE)
    }

    /// The messages of one account by what is compared of them, with the
    /// common numbers for their folders.
    fn sorted<'a>(&self, side: usize, account: &'a Account<'_>) -> io::Result<Vec<Mail<'a>>> {
        let folders = account.folders.len();
        let mut numbers = td_alloc::filled_vec(&ALLOC, folders, NOWHERE).map_err(full)?;
        for (number, pair) in self.all.iter().enumerate() {
            let at = pair.get(side).copied().flatten();
            if let Some(slot) = at.and_then(|at| numbers.get_mut(at)) {
                *slot = number;
            }
        }
        let mut all = td_alloc::with_capacity_in(&ALLOC, account.messages.len()).map_err(full)?;
        for message in &account.messages {
            let mut folders = Vec::new();
            for at in &message.folders {
                let number = numbers.get(*at).copied().unwrap_or(NOWHERE);
                td_alloc::push_in(&ALLOC, &mut folders, number).map_err(full)?;
            }
            folders.sort_unstable();
            td_alloc::push_in(&ALLOC, &mut all, Mail { message, folders }).map_err(full)?;
        }
        all.sort_unstable_by(Mail::whole);
        Ok(all)
    }
}

/// A message with the common numbers of its folders.
struct Mail<'a> {
    message: &'a Message,
    folders: Vec<usize>,
}

impl Mail<'_> {
    /// Whether it is in a folder that is not listed: two such compare as
    /// equal, and nobody knows whether they are.
    fn nowhere(&self) -> bool {
        self.folders.contains(&NOWHERE)
    }

    fn time(&self, other: &Self) -> Ordering {
        let key = |mail: &Self| mail.message.size;
        (self.message.received.cmp(&other.message.received)).then(key(self).cmp(&key(other)))
    }

    fn bytes(&self, other: &Self) -> Ordering {
        (self.time(other)).then_with(|| self.message.sum.cmp(&other.message.sum))
    }

    fn state(&self, other: &Self) -> Ordering {
        let flags = || self.message.flags.cmp(&other.message.flags);
        self.folders.cmp(&other.folders).then_with(flags)
    }

    fn whole(&self, other: &Self) -> Ordering {
        self.bytes(other).then_with(|| self.state(other))
    }
}

type Mails<'m, 'a> = Vec<&'m Mail<'a>>;

/// Gives each message there one here that `by` finds equal, and returns those
/// without, on either side. Both are in the order of `by`.
fn pairs<'m, 'a>(
    [there, here]: [Mails<'m, 'a>; 2],
    by: impl Fn(&Mail<'a>, &Mail<'a>) -> Ordering,
    mut pair: impl FnMut(&Mail<'a>, &Mail<'a>) -> io::Result<()>,
) -> io::Result<[Mails<'m, 'a>; 2]> {
    let (mut only_there, mut only_here) = (Vec::new(), Vec::new());
    let (mut there, mut here) = (there.into_iter().peekable(), here.into_iter().peekable());
    loop {
        let order = match (there.peek(), here.peek()) {
            (None, None) => return Ok([only_there, only_here]),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(old), Some(new)) => by(old, new),
        };
        let old = if order.is_le() { there.next() } else { None };
        let new = if order.is_ge() { here.next() } else { None };
        match (old, new) {
            (Some(old), Some(new)) => pair(old, new)?,
            (Some(old), None) => {
                td_alloc::push_in(&ALLOC, &mut only_there, old).map_err(full)?;
            }
            (None, Some(new)) => {
                td_alloc::push_in(&ALLOC, &mut only_here, new).map_err(full)?;
            }
            (None, None) => {}
        }
    }
}

/// What the lines of a report need of both accounts.
struct Lines<'a> {
    old: &'a Account<'a>,
    new: &'a Account<'a>,
    folders: &'a Folders,
    trees: [&'a Tree<'a>; 2],
}

impl Lines<'_> {
    /// Of the folder with this common number the path in the new account, or
    /// in the old one if it is only there.
    fn name(&self, number: usize) -> io::Result<String> {
        let [old, new] = self.trees;
        match self.folders.all.get(number) {
            Some([_, Some(at)]) => new.path(*at),
            Some([Some(at), None]) => old.path(*at),
            _ => td_alloc::string_in(&ALLOC, "a folder that is not listed").map_err(full),
        }
    }

    fn state(&self, mail: &Mail<'_>, out: &mut impl Write) -> io::Result<()> {
        for (at, number) in mail.folders.iter().enumerate() {
            let name = self.name(*number)?;
            write!(out, "{}{name}", if at == 0 { "in " } else { ", " })?;
        }
        if mail.folders.is_empty() {
            write!(out, "in no folder")?;
        }
        for (at, flag) in mail.message.flags.iter().enumerate() {
            write!(out, "{}{}", if at == 0 { "; " } else { " " }, Plain(flag))?;
        }
        Ok(())
    }

    fn one(
        &self,
        what: &str,
        account: &Account<'_>,
        mail: &Mail<'_>,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let Message {
            id, received, size, ..
        } = mail.message;
        let received = Plain(received);
        write!(
            out,
            "{what}: {received}, {size} bytes, {} there is {}, ",
            account.name,
            Plain(id)
        )?;
        self.state(mail, out)?;
        writeln!(out)
    }

    fn two(
        &self,
        what: &str,
        old: &Mail<'_>,
        new: &Mail<'_>,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let received = Plain(&old.message.received);
        writeln!(out, "{what}: {received}, {} bytes", old.message.size)?;
        for (account, mail) in [(self.old, old), (self.new, new)] {
            write!(out, "    {}: {}, ", account.name, Plain(&mail.message.id))?;
            self.state(mail, out)?;
            writeln!(out)?;
        }
        Ok(())
    }
}

/// How many messages a folder has, and one digest of all that is compared of
/// them.
struct Total {
    count: u64,
    /// Whether it has one without a digest.
    unread: bool,
    sum: Sha256,
}

impl Total {
    fn all(folders: usize, mails: &[Mail<'_>]) -> io::Result<Vec<Self>> {
        let mut totals = Vec::new();
        for _ in 0..folders {
            let total = Self {
                count: 0,
                unread: false,
                sum: Sha256::new(),
            };
            td_alloc::push_in(&ALLOC, &mut totals, total).map_err(full)?;
        }
        for mail in mails {
            for number in &mail.folders {
                if let Some(total) = totals.get_mut(*number) {
                    total.count += 1;
                    total.unread |= mail.message.sum.is_none();
                    total.add(mail);
                }
            }
        }
        Ok(totals)
    }

    fn add(&mut self, mail: &Mail<'_>) {
        let Message {
            received,
            size,
            flags,
            sum,
            ..
        } = mail.message;
        let mut text = |text: &str| {
            self.sum.update(&(text.len() as u64).to_le_bytes());
            self.sum.update(text.as_bytes());
        };
        text(received);
        for flag in flags {
            text(flag);
        }
        self.sum.update(&(flags.len() as u64).to_le_bytes());
        let no: Sum = [0; 32];
        self.sum.update(&size.to_le_bytes());
        self.sum.update(sum.as_ref().unwrap_or(&no));
        for number in &mail.folders {
            self.sum.update(&(*number as u64).to_le_bytes());
        }
        self.sum.update(&(mail.folders.len() as u64).to_le_bytes());
    }
}

/// The first half of a digest, which is enough to compare by eye.
fn short(total: Total) -> Sum {
    total.sum.finalize()
}

/// Writes the folders side by side, each difference, and what they come to.
/// Whether nothing is unexplained.
pub(super) fn write(
    old: &Account<'_>,
    new: &Account<'_>,
    switched: bool,
    out: &mut impl Write,
) -> io::Result<bool> {
    let trees = (Tree::new(&old.folders)?, Tree::new(&new.folders)?);
    let folders = Folders::new(&trees.0, &trees.1, [old, new])?;
    let (there, here) = (folders.sorted(0, old)?, folders.sorted(1, new)?);
    let lines = Lines {
        old,
        new,
        folders: &folders,
        trees: [&trees.0, &trees.1],
    };
    let mut wide = "Folder".len();
    for number in 0..folders.all.len() {
        wide = wide.max(lines.name(number)?.chars().count());
    }

    let read = old.notes.is_some() && new.notes.is_some();
    let mut lost = 0u64;
    let count = folders.all.len();
    let totals = Total::all(count, &there)?
        .into_iter()
        .zip(Total::all(count, &here)?);
    let (a, b) = (old.name, new.name);
    writeln!(out, "{:wide$}  {a:>9}  {b:>9}  {a:16}  {b:16}", "Folder")?;
    for ((number, pair), (left, right)) in folders.all.iter().enumerate().zip(totals) {
        let name = lines.name(number)?;
        let unread = read && (left.unread || right.unread);
        let (counts, sums) = ((left.count, right.count), (short(left), short(right)));
        let half = |sum: &'_ Sum| {
            let hex = Hex(sum.get(..8).unwrap_or_default());
            td_alloc::format_in(&ALLOC, format_args!("{hex}")).map_err(full)
        };
        let (c, d) = (half(&sums.0)?, half(&sums.1)?);
        let same = match sums.0 == sums.1 {
            _ if unread => "not all read",
            true => "same",
            false => "differs",
        };
        write!(
            out,
            "{name:wide$}  {:>9}  {:>9}  {c}  {d}  {same}",
            counts.0, counts.1
        )?;
        match pair {
            [Some(at), Some(_)] => {
                let before = trees.0.path(*at)?;
                if before != name {
                    write!(out, ", {before} at {a}")?;
                }
            }
            [Some(_), None] => {
                lost += 1;
                write!(out, ", no such folder at {b}")?;
            }
            _ => write!(out, ", only at {b}")?,
        }
        writeln!(out)?;
    }
    writeln!(out)?;

    let Found {
        same,
        trash,
        after,
        unexplained,
    } = messages(&lines, [&there, &here], switched, out)?;
    // What a server says may be any number.
    let mut unexplained = unexplained.saturating_add(lost);
    for (account, mails) in [(old, &there), (new, &here)] {
        let listed = account.messages.len() as u64;
        let name = account.name;
        let said = account.said;
        if said != listed {
            unexplained = unexplained.saturating_add(said.abs_diff(listed));
            writeln!(
                out,
                "{name} says that it has {said} messages and listed {listed}"
            )?;
        }
        for mail in mails.iter().filter(|mail| mail.nowhere()) {
            unexplained = unexplained.saturating_add(1);
            lines.one("folder not listed", account, mail, out)?;
        }
        let unread = account.unread();
        unexplained = unexplained.saturating_add(unread as u64);
        if unread > 0 {
            for mail in mails.iter().filter(|mail| mail.message.sum.is_none()) {
                lines.one("not read", account, mail, out)?;
                writeln!(out, "    {}", mail.message.why)?;
            }
            writeln!(out, "{name} did not give {unread} messages to read")?;
        }
    }
    let compared = if read {
        "time, size, folders, flags and every byte"
    } else {
        "time, size, folders and flags"
    };
    writeln!(out, "{same} messages are the same in {compared}")?;
    if trash > 0 {
        writeln!(
            out,
            "{trash} messages were deleted at {a} and lie in the Trash at {b}, as they should"
        )?;
    }
    if after > 0 {
        writeln!(
            out,
            "{after} messages came or changed since the switch, as --switched says"
        )?;
    }
    if unexplained == 0 {
        writeln!(
            out,
            "Nothing is unexplained: all {} messages of {a} are at {b}.",
            there.len()
        )?;
    } else {
        writeln!(
            out,
            "{unexplained} differences are unexplained: each has a line above."
        )?;
    }
    out.flush()?;
    Ok(unexplained == 0)
}

#[derive(Default)]
struct Found {
    same: u64,
    trash: u64,
    after: u64,
    unexplained: u64,
}

/// Writes a line for each message that is not the same in both accounts.
fn messages(
    lines: &Lines<'_>,
    all: [&[Mail<'_>]; 2],
    switched: bool,
    out: &mut impl Write,
) -> io::Result<Found> {
    let mut found = Found::default();
    let mut left: [Mails<'_, '_>; 2] = [Vec::new(), Vec::new()];
    for (left, all) in left.iter_mut().zip(all) {
        td_alloc::reserve_vec_exact(&ALLOC, left, all.len()).map_err(full)?;
        for mail in all {
            td_alloc::push_in(&ALLOC, left, mail).map_err(full)?;
        }
    }
    // The best partner first: of messages that have the same bytes, one that
    // is the same in all else.
    let read = lines.old.notes.is_some() && lines.new.notes.is_some();
    // Of two that were not read nobody knows whether they are the same.
    let unread = |mail: &Mail<'_>| read && mail.message.sum.is_none();
    let left = pairs(left, Mail::whole, |old, _| {
        found.same += u64::from(!unread(old) && !old.nowhere());
        Ok(())
    })?;
    let left = pairs(left, Mail::bytes, |old, new| {
        let what = if unread(old) {
            found.unexplained += 1;
            "other folders or flags, and not read"
        } else if switched {
            found.after += 1;
            "changed"
        } else {
            found.unexplained += 1;
            "other folders or flags"
        };
        lines.two(what, old, new, out)
    })?;
    let [only_there, only_here] = pairs(left, Mail::time, |old, new| {
        // One that was not read is counted as that.
        if old.message.sum.is_some() && new.message.sum.is_some() {
            found.unexplained += 1;
            lines.two("other bytes", old, new, out)?;
        } else if old.state(new).is_ne() {
            found.unexplained += 1;
            lines.two("other folders or flags, and not read", old, new, out)?;
        }
        Ok(())
    })?;
    for mail in only_there {
        found.unexplained += 1;
        lines.one("missing", lines.old, mail, out)?;
    }
    let trash = |folder: &Mailbox| folder.role.as_deref() == Some("trash");
    let trash = lines.new.folders.iter().position(trash);
    let trash = trash.map(|at| lines.folders.number(1, at));
    for mail in only_here {
        let what = if trash.is_some_and(|trash| mail.folders == [trash]) {
            found.trash += 1;
            "deleted"
        } else if switched {
            found.after += 1;
            "only here"
        } else {
            found.unexplained += 1;
            "only here"
        };
        lines.one(what, lines.new, mail, out)?;
    }
    Ok(found)
}
