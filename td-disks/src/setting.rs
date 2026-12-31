// Bounded extra-volume changes shared with the secure-attention description.
// Keep this file self-contained for td-authd.

pub const MAX_NAME: usize = 16;
/// The settings intake carries at most 79 payload bytes, `volume ` among
/// them (td-authd/DESIGN.md); the longest add is 68.
pub const MAX_ENCODED: usize = 79 - "volume ".len();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Btrfs,
    Ext4,
}

impl Kind {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "btrfs" => Ok(Self::Btrfs),
            "ext4" => Ok(Self::Ext4),
            _ => Err("filesystem must be btrfs or ext4".into()),
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Btrfs => "btrfs",
            Self::Ext4 => "ext4",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    /// nodev,nosuid,noexec: nothing on the volume runs.
    Data,
    /// nodev,nosuid: programs on the volume may run, without privilege.
    Exec,
}

impl Mode {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "data" => Ok(Self::Data),
            "exec" => Ok(Self::Exec),
            _ => Err("mode must be data or exec".into()),
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::Exec => "exec",
        }
    }

    pub fn flags(self) -> &'static str {
        match self {
            Self::Data => "nodev,nosuid,noexec",
            Self::Exec => "nodev,nosuid",
        }
    }
}

/// A filesystem UUID, held as its 16 bytes and written in canonical
/// lowercase 8-4-4-4-12 form.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Uuid(pub [u8; 16]);

impl Uuid {
    pub fn parse(text: &str) -> Result<Self, String> {
        let bytes = text.as_bytes();
        if bytes.len() != 36 {
            return Err("UUID must be 8-4-4-4-12 hexadecimal".into());
        }
        let mut out = [0u8; 16];
        let mut nibbles = 0usize;
        for (index, byte) in bytes.iter().enumerate() {
            if matches!(index, 8 | 13 | 18 | 23) {
                if *byte != b'-' {
                    return Err("UUID must be 8-4-4-4-12 hexadecimal".into());
                }
                continue;
            }
            let value = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                _ => return Err("UUID must be lowercase hexadecimal".into()),
            };
            let slot = out
                .get_mut(nibbles / 2)
                .ok_or("UUID must be 8-4-4-4-12 hexadecimal")?;
            *slot = (*slot << 4) | value;
            nibbles += 1;
        }
        if out == [0; 16] {
            return Err("the nil UUID names no filesystem".into());
        }
        Ok(Self(out))
    }
}

impl core::fmt::Display for Uuid {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) {
                out.write_str("-")?;
            }
            write!(out, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// A volume name: its mount point under `/mnt`.
pub fn name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_NAME
        && !text.starts_with('-')
        && text
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Change {
    Add {
        name: String,
        uuid: Uuid,
        kind: Kind,
        mode: Mode,
    },
    Remove {
        name: String,
    },
}

impl Change {
    /// The words after `volume`: `add NAME UUID KIND MODE` or `remove NAME`.
    pub fn parse(words: &[&str]) -> Result<Self, String> {
        match words {
            ["add", volume, uuid, kind, mode] if name(volume) => Ok(Self::Add {
                name: (*volume).into(),
                uuid: Uuid::parse(uuid)?,
                kind: Kind::parse(kind)?,
                mode: Mode::parse(mode)?,
            }),
            ["remove", volume] if name(volume) => Ok(Self::Remove {
                name: (*volume).into(),
            }),
            _ => Err(
                "expected add NAME UUID btrfs|ext4 data|exec, or remove NAME; \
                 NAME is 1-16 of a-z, 0-9 and -"
                    .into(),
            ),
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Add { name, .. } | Self::Remove { name } => name,
        }
    }

    pub fn words(&self) -> Vec<String> {
        match self {
            Self::Add {
                name,
                uuid,
                kind,
                mode,
            } => vec![
                "add".into(),
                name.clone(),
                uuid.to_string(),
                kind.word().into(),
                mode.word().into(),
            ],
            Self::Remove { name } => vec!["remove".into(), name.clone()],
        }
    }

    pub fn encode(&self) -> String {
        self.words().join(" ")
    }

    pub fn decode(text: &str) -> Result<Self, String> {
        if text.len() > MAX_ENCODED {
            return Err("volume change is too long".into());
        }
        let words: Vec<&str> = text.split(' ').collect();
        let change = Self::parse(&words)?;
        if change.encode() != text {
            return Err("volume change is not canonical".into());
        }
        Ok(change)
    }

    /// What the secure-attention review shows, in the renderer's glyphs.
    /// Rows starting with an `ARGUMENTS` label may wrap; every other row
    /// fits the prompt's 34 columns.
    pub fn describe(&self) -> Vec<String> {
        match self {
            Self::Add {
                name,
                uuid,
                kind,
                mode,
            } => vec![
                format!("VOLUME: {name}"),
                format!("UUID: {uuid}"),
                format!(
                    "MOUNTS {} AT /MNT AT EVERY BOOT",
                    kind.word().to_uppercase()
                ),
                match mode {
                    Mode::Data => "NO PROGRAMS; NO SETUID; NO DEVICES".into(),
                    Mode::Exec => "PROGRAMS RUN; NO SETUID OR DEVICES".into(),
                },
                "FILES KEEP THEIR DISK OWNERS".into(),
                "ANY DISK WITH THIS UUID MOUNTS".into(),
            ],
            Self::Remove { name } => vec![
                format!("VOLUME: {name}"),
                "NO LONGER MOUNTED AT BOOT".into(),
                "UNMOUNTED NOW; REFUSED IF IN USE".into(),
            ],
        }
    }
}

/// The settings request for a raw write ends with its ID.
pub const WRITE: &str = "disk-write ";
/// Root's directory, mode 0700, with the records of raw writes that wait and
/// the sockets of their approvals.
pub const WRITES: &str = "/run/td-disks/writes";
/// The record in `WRITES` that says what `ID` writes over is named
/// `write-ID`, in lowercase hexadecimal.
pub const WRITE_RECORD: &str = "write-";
/// A whole record's bytes at most.
pub const WRITE_BYTES: usize = 1024;
/// What a disk holds now, as the prompt shows it.
pub const HOLDS_BYTES: usize = 64;
/// A model or serial number as the disk gave it, cut to this many bytes.
/// The prompt shows fewer.
pub const RAW_LABEL: usize = 128;

/// Bytes as lowercase hexadecimal.
pub struct Hex<'a>(pub &'a [u8]);

impl core::fmt::Display for Hex<'_> {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.iter().try_for_each(|byte| write!(out, "{byte:02x}"))
    }
}

/// `text`'s bytes in `out`, if it is their one lowercase spelling.
fn unhex<'a>(text: &str, out: &'a mut [u8]) -> Option<&'a [u8]> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let (pairs, []) = text.as_bytes().as_chunks::<2>() else {
        return None;
    };
    let out = out.get_mut(..pairs.len())?;
    for (slot, [high, low]) in out.iter_mut().zip(pairs) {
        *slot = digit(*high)? << 4 | digit(*low)?;
    }
    Some(out)
}

/// A raw write's random ID.
pub fn write_id(text: &str) -> Option<[u8; 16]> {
    let mut id = [0; 16];
    (unhex(text, &mut id)?.len() == id.len()).then_some(id)
}

/// What a disk holds, in the words and mapped labels root puts together:
/// never a byte of the disk's own.
pub fn holds(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= HOLDS_BYTES
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b" ._-;".contains(&byte))
}

/// One raw write as root's record describes it (td-disks/DESIGN.md, "Raw
/// writing"): the disk by name and sequence number, and what the person is
/// to recognize it by.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Write<'a> {
    pub id: [u8; 16],
    pub disk: &'a str,
    pub sequence: u64,
    pub bytes: u64,
    pub model: Option<&'a [u8]>,
    pub serial: Option<&'a [u8]>,
    pub holds: &'a str,
}

impl<'a> Write<'a> {
    /// The one line `Display` writes; the labels' bytes go to `labels`.
    pub fn parse(text: &'a str, labels: &'a mut [[u8; RAW_LABEL]; 2]) -> Option<Self> {
        let mut fields = text.strip_suffix('\n')?.splitn(7, ' ');
        let mut next = || fields.next();
        let number = |text: &str| {
            let value = text.parse::<u64>().ok()?;
            (value != 0 && text.bytes().all(|b| b.is_ascii_digit()) && !text.starts_with('0'))
                .then_some(value)
        };
        let [model, serial] = labels;
        let id = write_id(next()?)?;
        let disk = next()?;
        let sequence = number(next()?)?;
        let bytes = number(next()?)?;
        let model = label(next()?, model)?;
        let serial = label(next()?, serial)?;
        let held = next()?;
        (disk.bytes().all(|b| b.is_ascii_alphanumeric()) && !disk.is_empty() && holds(held))
            .then_some(Self {
                id,
                disk,
                sequence,
                bytes,
                model,
                serial,
                holds: held,
            })
    }
}

/// `-` for a label the disk does not report, else `x` and its bytes.
fn label<'a>(text: &str, out: &'a mut [u8]) -> Option<Option<&'a [u8]>> {
    if text == "-" {
        return Some(None);
    }
    unhex(text.strip_prefix('x')?, out).map(Some)
}

impl core::fmt::Display for Write<'_> {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            out,
            "{} {} {} {} ",
            Hex(&self.id),
            self.disk,
            self.sequence,
            self.bytes
        )?;
        for label in [self.model, self.serial] {
            match label {
                Some(bytes) => write!(out, "x{} ", Hex(bytes))?,
                None => out.write_str("- ")?,
            }
        }
        writeln!(out, "{}", self.holds)
    }
}

/// Description rows whose text after the label is an argument.
pub const ARGUMENTS: &[&str] = &["VOLUME: ", "UUID: "];

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn changes_round_trip_canonically() {
        for text in [
            "add backup 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs data",
            "add old-root 00000000-0000-0000-0000-000000000001 ext4 exec",
            "remove backup",
        ] {
            assert_eq!(Change::decode(text).unwrap().encode(), text);
        }
    }

    #[test]
    fn refuses_paths_injection_and_noncanonical_text() {
        for text in [
            "add ../etc 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs data",
            "add a/b 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs data",
            "add -x 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs data",
            "add Backup 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs data",
            "add backup 3F1C2A4E-9B7D-4C21-8E55-0D6A7B8C9E10 btrfs data",
            "add backup 3f1c2a4e9b7d4c218e550d6a7b8c9e10 btrfs data",
            "add backup 00000000-0000-0000-0000-000000000000 btrfs data",
            "add backup 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 vfat data",
            "add backup 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs suid",
            "add backup 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs data ",
            "add  backup 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs data",
            "remove backup\n",
            "remove",
            "remove a b",
            "",
        ] {
            assert!(Change::decode(text).is_err(), "{text:?}");
        }
        let long = format!("remove {}", "a".repeat(MAX_NAME + 1));
        assert!(Change::decode(&long).is_err());
        let longest = format!("remove {}", "a".repeat(MAX_NAME));
        assert!(Change::decode(&longest).is_ok());
        // The longest change still fits the intake's 79-byte payload.
        let add = format!(
            "add {} 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs data",
            "a".repeat(MAX_NAME)
        );
        assert!(Change::decode(&add).is_ok());
        assert!(format!("volume {add}").len() <= 79);
    }

    #[test]
    fn a_write_record_round_trips_and_admits_no_other_spelling() {
        let write = Write {
            id: [0xa5; 16],
            disk: "sdc",
            sequence: 17,
            bytes: 31_042_043_904,
            model: Some(b"Ultra \xff\n"),
            serial: None,
            holds: "vfat CAMERA; ext4",
        };
        let text = write.to_string();
        assert_eq!(
            text,
            "a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5 sdc 17 31042043904 x556c74726120ff0a - vfat CAMERA; ext4\n"
        );
        let parse = |text: &str| {
            let mut labels = [[0; RAW_LABEL]; 2];
            Write::parse(text, &mut labels).map(|write| write.to_string())
        };
        assert_eq!(parse(&text).as_deref(), Some(text.as_str()));
        for (from, to) in [
            ("a5 ", "A5 "),
            ("a5 ", " "),
            ("sdc", "../sdc"),
            ("sdc ", ""),
            (" 17", " 017"),
            (" 17", " +17"),
            (" 17", " 0"),
            ("x55", "55"),
            ("x55", "x5"),
            (";", "\x1b"),
            (" vfat CAMERA; ext4", " "),
            (" ext4\n", " ext4"),
            (" ext4\n", " ext4\n\n"),
        ] {
            assert_eq!(parse(&text.replacen(from, to, 1)), None, "{from:?} {to:?}");
        }
        // The longest one fits its bound and says a length no longer does.
        let held = "a".repeat(HOLDS_BYTES);
        let mut longest = Write {
            id: [0; 16],
            disk: "mmcblk0",
            sequence: u64::MAX,
            bytes: u64::MAX,
            model: Some(&[0xff; RAW_LABEL]),
            serial: Some(&[0xff; RAW_LABEL]),
            holds: &held,
        };
        assert!(longest.to_string().len() <= WRITE_BYTES);
        assert!(parse(&longest.to_string()).is_some());
        longest.model = Some(&[0xff; RAW_LABEL + 1]);
        assert_eq!(parse(&longest.to_string()), None);
        // Its request fits the settings intake's payload.
        assert!(WRITE.len() + 32 <= 79);
        assert_eq!(write_id(&"a5".repeat(16)), Some([0xa5; 16]));
        for text in ["", "a5", &"a5".repeat(17), &"g5".repeat(16)] {
            assert_eq!(write_id(text), None);
        }
    }

    #[test]
    fn uuid_display_is_the_parsed_text() {
        let text = "0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9";
        assert_eq!(Uuid::parse(text).unwrap().to_string(), text);
    }

    #[test]
    fn descriptions_stay_in_the_renderers_glyphs() {
        let allowed = |c: char| c.is_ascii_alphanumeric() || " :;-+/_.?".contains(c);
        for change in [
            Change::decode("add backup 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs data").unwrap(),
            Change::decode("add x 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 ext4 exec").unwrap(),
            Change::decode("remove backup").unwrap(),
        ] {
            let lines = change.describe();
            let arguments = lines
                .iter()
                .filter(|line| ARGUMENTS.iter().any(|label| line.starts_with(label)))
                .count();
            let expected = match change {
                Change::Add { .. } => 2,
                Change::Remove { .. } => 1,
            };
            assert_eq!(arguments, expected);
            for line in lines {
                assert!(line.chars().all(allowed), "{line}");
                let argument = ARGUMENTS.iter().any(|label| line.starts_with(label));
                assert!(argument || line.len() <= 34, "{line}");
            }
        }
    }
}
