//! Concatenate byte streams. Keep diagnostics off stdout, which boot scripts
//! capture as a deployment identifier.
use crate::allocation::Alloc;
use crate::text::{self, Error, Status, Work};
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;

#[derive(Default)]
struct Style {
    number: bool,
    nonblank: bool,
    squeeze: bool,
    ends: bool,
    tabs: bool,
    visible: bool,
    column: bool,
    blank: bool,
    line: u64,
}

impl Style {
    fn copy(&mut self, bytes: &[u8], out: &mut dyn Write) -> Work {
        if !(self.number || self.squeeze || self.ends || self.tabs || self.visible) {
            out.write_all(bytes)?;
            return Ok(());
        }
        for &b in bytes {
            let blank = !self.column && b == b'\n';
            if blank && self.blank && self.squeeze {
                continue;
            }
            if !self.column && self.number && !(self.nonblank && blank) {
                self.line += 1;
                write!(out, "{:6}\t", self.line)?;
            }
            self.blank = blank;
            self.column = b != b'\n';
            match b {
                b'\n' if self.ends => out.write_all(b"$\n")?,
                b'\t' if self.tabs => out.write_all(b"^I")?,
                b'\n' | b'\t' => out.write_all(&[b])?,
                _ if self.visible => {
                    if b >= 128 {
                        out.write_all(b"M-")?
                    }
                    match b & 127 {
                        c @ 0..=31 => out.write_all(&[b'^', c + 64])?,
                        127 => out.write_all(b"^?")?,
                        c => out.write_all(&[c])?,
                    }
                }
                _ => out.write_all(&[b])?,
            }
        }
        Ok(())
    }
}

fn concat(mut args: &[OsString], out: &mut dyn Write) -> Work<u8> {
    let mut style = Style::default();
    while let Some((arg, rest)) = args.split_first() {
        if arg == "--" {
            args = rest;
            break;
        }
        if arg == "-" || !arg.as_bytes().starts_with(b"-") {
            break;
        }
        let opts = match text::plain(arg)? {
            "--number" => "n",
            "--number-nonblank" => "b",
            "--squeeze-blank" => "s",
            "--show-all" => "A",
            "--show-ends" => "E",
            "--show-tabs" => "T",
            "--show-nonprinting" => "v",
            s => s.strip_prefix('-').unwrap_or_default(),
        };
        for c in opts.chars() {
            match c {
                'u' => (),
                'n' => style.number = true,
                'b' => {
                    style.number = true;
                    style.nonblank = true;
                }
                's' => style.squeeze = true,
                'T' | 't' | 'E' | 'e' | 'v' | 'A' => {
                    style.tabs |= matches!(c, 't' | 'T' | 'A');
                    style.ends |= matches!(c, 'e' | 'E' | 'A');
                    style.visible |= matches!(c, 't' | 'e' | 'v' | 'A');
                }
                _ => return Err(Error::Usage("usage: cat [-AbeEnstTuv] [FILE...]")),
            }
        }
        args = rest;
    }
    text::files("cat", args, |_, input| {
        text::chunks(input, |block| {
            style.copy(block, out)?;
            out.flush()?;
            Ok(true)
        })
    })
}

pub fn run(_: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = text::info(args, "cat", "[-AbeEnstTuv] [FILE...]") {
        return info;
    }
    text::run("cat", |out| concat(args, out))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn a_missing_file_sets_the_status_without_stopping_or_polluting_stdout() {
        let d = td_fs::TempDir::new("td-util-cat").unwrap();
        let file = d.path().join("good");
        std::fs::write(&file, b"payload\xff").unwrap();
        let mut out = Vec::new();
        assert_eq!(
            concat(&[d.path().join("missing").into(), file.into()], &mut out).unwrap(),
            1
        );
        assert_eq!(out, b"payload\xff");
    }
    #[test]
    fn a_zero_length_stat_still_yields_contents() {
        let mut out = Vec::new();
        assert_eq!(concat(&["/proc/self/cmdline".into()], &mut out).unwrap(), 0);
        assert!(!out.is_empty());
    }
    #[test]
    fn style_survives_fragmentation() {
        let mut style = Style {
            number: true,
            nonblank: true,
            squeeze: true,
            ends: true,
            tabs: true,
            visible: true,
            ..Style::default()
        };
        let mut out = Vec::new();
        style.copy(b"ab\n\n", &mut out).unwrap();
        style.copy(b"\n\t\xff\n", &mut out).unwrap();
        assert_eq!(out, b"     1\tab$\n$\n     2\t^IM-^?$\n");
    }
}
