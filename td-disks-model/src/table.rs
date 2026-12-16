//! The machine's extra-volume table: `/var/lib/td/volumes/table`.

use crate::setting::{name, Change, Kind, Mode, Uuid};
use td_std::prelude::*;

pub const HEADER: &str = "td-volumes-v1";
pub const MAX_ROWS: usize = 16;
pub const MAX_BYTES: usize = 4096;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Row {
    pub name: String,
    pub uuid: Uuid,
    pub kind: Kind,
    pub mode: Mode,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Table {
    pub rows: Vec<Row>,
}

impl Table {
    /// The whole file, refused on any line it does not write itself.
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.len() > MAX_BYTES {
            return Err("volume table is too large".into());
        }
        let mut lines = text.split_terminator('\n');
        if lines.next() != Some(HEADER) || !text.ends_with('\n') {
            return Err("volume table has no td-volumes-v1 header".into());
        }
        let mut table = Self::default();
        for line in lines {
            let mut words = line.split(' ');
            let (Some(volume), Some(uuid), Some(kind), Some(mode), None) = (
                words.next(),
                words.next(),
                words.next(),
                words.next(),
                words.next(),
            ) else {
                return Err(format!("malformed volume row {line:?}"));
            };
            if !name(volume) {
                return Err(format!("invalid volume name {volume:?}"));
            }
            table.insert(Row {
                name: volume.into(),
                uuid: Uuid::parse(uuid)?,
                kind: Kind::parse(kind)?,
                mode: Mode::parse(mode)?,
            })?;
        }
        Ok(table)
    }

    pub fn format(&self) -> String {
        let mut text = format!("{HEADER}\n");
        for row in &self.rows {
            text.push_str(&format!(
                "{} {} {} {}\n",
                row.name,
                row.uuid,
                row.kind.word(),
                row.mode.word()
            ));
        }
        text
    }

    pub fn get(&self, volume: &str) -> Option<&Row> {
        self.rows.iter().find(|row| row.name == volume)
    }

    fn insert(&mut self, row: Row) -> Result<(), String> {
        if self.rows.len() >= MAX_ROWS {
            return Err(format!("at most {MAX_ROWS} extra volumes"));
        }
        if self.get(&row.name).is_some() {
            return Err(format!("volume {} is already named", row.name));
        }
        if self.rows.iter().any(|other| other.uuid == row.uuid) {
            return Err(format!("filesystem {} is already a volume", row.uuid));
        }
        self.rows.push(row);
        Ok(())
    }

    /// The table after `change`, or why it cannot apply.
    pub fn changed(&self, change: &Change) -> Result<Self, String> {
        let mut next = self.clone();
        match change {
            Change::Add {
                name,
                uuid,
                kind,
                mode,
            } => next.insert(Row {
                name: name.clone(),
                uuid: *uuid,
                kind: *kind,
                mode: *mode,
            })?,
            Change::Remove { name } => {
                let before = next.rows.len();
                next.rows.retain(|row| &row.name != name);
                if next.rows.len() == before {
                    return Err(format!("no volume is named {name}"));
                }
            }
        }
        Ok(next)
    }
}

/// Source and target fields decoded in the mount table's original storage.
/// Linux pathnames cannot contain NUL, so it can delimit unescaped fields.
pub struct Mounts(String);
impl Mounts {
    pub fn parse(text: String) -> Option<Self> {
        let mut bytes = text.into_bytes();
        if bytes.contains(&0) {
            return None;
        }
        let (mut at, mut written) = (0usize, 0usize);
        while at < bytes.len() {
            let tail = bytes.get(at..)?;
            let end = at + tail.iter().position(|&b| b == b'\n').unwrap_or(tail.len());
            let limit = if end < bytes.len() && end > at && bytes.get(end - 1) == Some(&b'\r') {
                end - 1
            } else {
                end
            };
            let line = bytes.get(at..limit)?;
            if let Some(space) = line.iter().position(|&b| b == b' ') {
                let second = at + space + 1;
                let rest = bytes.get(second..limit)?;
                let last = second + rest.iter().position(|&b| b == b' ').unwrap_or(rest.len());
                for (mut i, stop) in [(at, at + space), (second, last)] {
                    while i < stop {
                        let field = bytes.get(i..stop)?;
                        let (byte, step) = match field.get(..4) {
                            Some(br"\040") => (b' ', 4),
                            Some(br"\011") => (b'\t', 4),
                            Some(br"\012") => (b'\n', 4),
                            Some(br"\134") => (b'\\', 4),
                            _ => (*field.first()?, 1),
                        };
                        *bytes.get_mut(written)? = byte;
                        written += 1;
                        i += step;
                    }
                    // The last unterminated line may need a delimiter beyond its end.
                    if written < bytes.len() {
                        *bytes.get_mut(written)? = 0;
                        written += 1;
                    }
                }
            }
            at = end + 1;
        }
        bytes.truncate(written);
        Some(Self(String::from_utf8(bytes).ok()?))
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        let mut fields = self.0.split('\0');
        core::iter::from_fn(move || Some((fields.next()?, fields.next()?)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    #[test]
    fn mount_fields_decode_once_and_preserve_final_lines() {
        let raw = "one /a\\040b type rw\r\nskip\ntwo \\134040\\011\\012 z\nthree /ö";
        let mounts = super::Mounts::parse(raw.into()).unwrap();
        assert!(mounts
            .iter()
            .eq([("one", "/a b"), ("two", "\\040\t\n"), ("three", "/ö")]));
        assert!(super::Mounts::parse("a b\0".into()).is_none());
        assert!(super::Mounts::parse("a b".into())
            .unwrap()
            .iter()
            .eq([("a", "b")]));
    }
    use super::*;

    const A: &str = "3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10";
    const B: &str = "0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9";

    #[test]
    fn table_round_trips_and_changes() {
        let empty = Table::parse("td-volumes-v1\n").unwrap();
        assert!(empty.rows.is_empty());
        let add = Change::decode(&format!("add backup {A} btrfs data")).unwrap();
        let one = empty.changed(&add).unwrap();
        let text = one.format();
        assert_eq!(text, format!("td-volumes-v1\nbackup {A} btrfs data\n"));
        assert_eq!(Table::parse(&text).unwrap(), one);
        assert!(one.changed(&add).is_err(), "same name twice");
        let same_fs = Change::decode(&format!("add other {A} btrfs data")).unwrap();
        assert!(one.changed(&same_fs).is_err(), "same filesystem twice");
        let two = one
            .changed(&Change::decode(&format!("add old {B} ext4 exec")).unwrap())
            .unwrap();
        let removed = two
            .changed(&Change::decode("remove backup").unwrap())
            .unwrap();
        assert_eq!(removed.rows.len(), 1);
        assert_eq!(removed.rows[0].name, "old");
        assert!(removed
            .changed(&Change::decode("remove backup").unwrap())
            .is_err());
    }

    #[test]
    fn table_refuses_what_it_did_not_write() {
        for text in [
            "",
            "td-volumes-v1",
            "td-volumes-v2\n",
            &format!("td-volumes-v1\nbackup {A} btrfs data"),
            &format!("td-volumes-v1\nbackup {A} btrfs data extra\n"),
            &format!("td-volumes-v1\n../x {A} btrfs data\n"),
            &format!("td-volumes-v1\nbackup {A} vfat data\n"),
            &format!("td-volumes-v1\nbackup {A} btrfs data\nbackup {B} ext4 data\n"),
            &format!("td-volumes-v1\nbackup {A} btrfs data\n\n"),
        ] {
            assert!(Table::parse(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn table_holds_at_most_sixteen() {
        let mut table = Table::default();
        for index in 0..MAX_ROWS {
            let uuid = format!("00000000-0000-0000-0000-{:012x}", index + 1);
            table = table
                .changed(&Change::decode(&format!("add v{index} {uuid} ext4 data")).unwrap())
                .unwrap();
        }
        let extra = Change::decode(&format!("add more {A} ext4 data")).unwrap();
        assert!(table.changed(&extra).is_err());
        assert!(table.format().len() <= MAX_BYTES);
    }
}
