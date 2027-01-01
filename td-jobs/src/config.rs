use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::{read_into, Error, Result};

// One reusable buffer, as large as Linux permits a single argument to be.
pub const BUFFER: usize = 128 * 1024 + 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Every {
    Hour,
    Day,
    Week,
}

impl Every {
    pub fn seconds(self) -> i64 {
        match self {
            Self::Hour => 3600,
            Self::Day => 86_400,
            Self::Week => 604_800,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct Job<'a> {
    pub every: Every,
    pub run: &'a str,
}

pub fn trusted(metadata: &std::fs::Metadata, uid: u32) -> Result<()> {
    if metadata.uid() != uid || metadata.mode() & 0o022 != 0 {
        return Err(Error::Reason(
            "must belong to you and not be writable by others",
        ));
    }
    Ok(())
}

pub fn read<'a>(path: &Path, uid: u32, buffer: &'a mut [u8; BUFFER]) -> Result<Job<'a>> {
    let (file, metadata) = td_fs::open_real_file(path, "job file")?;
    trusted(&metadata, uid)?;
    let bytes = read_into(
        file,
        buffer,
        "job file exceeds 128 KiB, put long commands in a script",
    )?;
    parse(std::str::from_utf8(bytes).map_err(|_| Error::Reason("job file is not UTF-8"))?)
}

fn parse(text: &str) -> Result<Job<'_>> {
    if text.contains('\0') {
        return Err(Error::Reason("job file contains a NUL"));
    }
    let mut every = None;
    let mut run = None;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or(Error::Reason("expected key = value"))?;
        let value = value.trim();
        match key.trim() {
            "every" if every.is_some() => return Err(Error::Reason("duplicate every")),
            "every" => {
                every = Some(match value {
                    "hour" => Every::Hour,
                    "day" => Every::Day,
                    "week" => Every::Week,
                    _ => return Err(Error::Reason("every must be hour, day or week")),
                })
            }
            "run" if run.is_some() => return Err(Error::Reason("duplicate run")),
            "run" if value.is_empty() => return Err(Error::Reason("empty run command")),
            "run" => run = Some(value),
            _ => return Err(Error::Reason("expected every or run")),
        }
    }
    Ok(Job {
        every: every.ok_or(Error::Reason("missing every"))?,
        run: run.ok_or(Error::Reason("missing run"))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_fields_in_either_order() -> Result<()> {
        assert_eq!(
            parse(" # script\r\nrun=sh folder/day.sh x=42\n\n every = day \n")?,
            Job {
                every: Every::Day,
                run: "sh folder/day.sh x=42"
            }
        );
        for text in [
            "",
            "every = hour",
            "run=x",
            "every=minute\nrun=x",
            "run=x\nevery=day\nevery=week",
            "every=day\nrun=x\nrun=y",
            "every=week\nrun=  ",
            "every=week\nrun=x\nwhen=5",
            "every=day\nrun=x\0y",
            "every hour\nrun=foo",
        ] {
            assert!(parse(text).is_err(), "{text:?}");
        }
        Ok(())
    }
}
