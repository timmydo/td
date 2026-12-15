//! Stateless v2 commands for a single published branch.
use crate::{request_length, Format, Tip};
use core::str;

#[derive(Debug, PartialEq, Eq)]
pub enum Response {
    Refs {
        head: bool,
        branch: bool,
        symrefs: bool,
    },
    Nak,
    Pack,
}

struct Request<'a> {
    bytes: &'a [u8],
    remaining: usize,
}

impl<'a> Request<'a> {
    fn line(&mut self) -> Option<&'a [u8]> {
        self.remaining = self.remaining.checked_sub(1)?;
        let len = request_length(self.bytes.first_chunk()?)?;
        let (raw, tail) = self.bytes.get(4..)?.split_at_checked(len)?;
        self.bytes = tail;
        let line = raw.strip_suffix(b"\n").unwrap_or(raw);
        if line.is_empty() || line.iter().any(u8::is_ascii_control) {
            return None;
        }
        Some(line)
    }
    fn take(&mut self, marker: &[u8]) -> bool {
        if let Some(tail) = self.bytes.strip_prefix(marker) {
            self.bytes = tail;
            true
        } else {
            false
        }
    }

    fn refs(&mut self, tip: Tip<'_>) -> Option<Response> {
        let (mut head, mut branch, mut filtered, mut symrefs) = (false, false, false, false);
        while !self.take(b"0000") {
            match self.line()? {
                b"peel" | b"unborn" => {}
                b"symrefs" => symrefs = true,
                arg => {
                    let prefix = arg.strip_prefix(b"ref-prefix ")?;
                    filtered = true;
                    head |= b"HEAD".starts_with(prefix);
                    branch |= tip.reference().as_bytes().starts_with(prefix);
                }
            }
        }
        Some(Response::Refs {
            head: !filtered || head,
            branch: !filtered || branch,
            symrefs,
        })
    }

    fn fetch(&mut self, tip: Tip<'_>) -> Option<Response> {
        let (mut want, mut offsets, mut done, mut have) = (false, false, false, false);
        while !self.take(b"0000") {
            let line = str::from_utf8(self.line()?).ok()?;
            if done {
                return None;
            }
            match line {
                "ofs-delta" => offsets = true,
                "thin-pack" | "no-progress" | "include-tag" => {}
                "done" if want => done = true,
                _ if line.strip_prefix("want ") == Some(tip.id()) => want = true,
                _ if want
                    && line
                        .strip_prefix("have ")
                        .is_some_and(|id| tip.format().valid_id(id)) =>
                {
                    have = true
                }
                _ => return None,
            }
        }
        if !offsets || !want {
            return None;
        }
        if done {
            Some(Response::Pack)
        } else if have {
            Some(Response::Nak)
        } else {
            None
        }
    }
}

/// Parse a complete request before writing any response. Never consult
/// another ref or use haves to select objects outside this snapshot.
pub fn request(tip: Tip<'_>, bytes: &[u8]) -> Option<Response> {
    let mut input = Request {
        bytes,
        remaining: 1 << 20,
    };
    let command = input.line()?.strip_prefix(b"command=")?;
    let (mut format, mut agent) = (false, false);
    while !input.bytes.starts_with(b"0000") && !input.take(b"0001") {
        let cap = input.line()?;
        if let Some(name) = cap.strip_prefix(b"object-format=") {
            if format || name != tip.format().name().as_bytes() {
                return None;
            }
            format = true;
        } else if !agent
            && cap
                .strip_prefix(b"agent=")
                .is_some_and(|v| !v.is_empty() && v.is_ascii())
        {
            agent = true;
        } else {
            return None;
        }
    }
    if !format && tip.format() == Format::Sha256 {
        return None;
    }
    let result = match command {
        b"ls-refs" => input.refs(tip)?,
        b"fetch" => input.fetch(tip)?,
        _ => return None,
    };
    input.bytes.is_empty().then_some(result)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fmt::Write;
    fn packet(lines: &[&str]) -> String {
        let mut raw = String::new();
        for line in lines {
            if *line == "delim" {
                raw.push_str("0001");
            } else {
                writeln!(&mut raw, "{:04x}{line}", line.len() + 5).unwrap();
            }
        }
        raw.push_str("0000");
        raw
    }

    #[test]
    fn filter_only_the_two_advertised_names() {
        let id = "1".repeat(40);
        let tip = Tip::from_ref(Format::Sha1, &id, "refs/heads/main").unwrap();
        for (prefix, head, branch) in [
            ("HEAD", true, false),
            ("refs/heads/", false, true),
            ("refs/tags/", false, false),
            ("", true, true),
        ] {
            let input = packet(&[
                "command=ls-refs",
                "agent=git/2",
                "delim",
                "peel",
                "symrefs",
                &format!("ref-prefix {prefix}"),
            ]);
            assert_eq!(
                request(tip, input.as_bytes()),
                Some(Response::Refs {
                    head,
                    branch,
                    symrefs: true
                })
            );
        }
    }

    #[test]
    fn packet_bounds() {
        let mut input = Request {
            bytes: b"0005a0005b",
            remaining: 1,
        };
        assert_eq!(input.line(), Some(b"a".as_slice()));
        assert_eq!(input.line(), None);
        for bytes in ["0005\n", "0007a\r\n", "0006x\0", "0004", "ffff"] {
            assert_eq!(
                Request {
                    bytes: bytes.as_bytes(),
                    remaining: 1
                }
                .line(),
                None
            );
        }
    }

    #[test]
    fn capabilities_and_optional_delimiter() {
        for format in [Format::Sha1, Format::Sha256] {
            let id = "1".repeat(format.width() * 2);
            let tip = Tip::from_ref(format, &id, "refs/heads/main").unwrap();
            let algo = format!("object-format={}", format.name());
            let cmd = "command=ls-refs";
            let all = || {
                Some(Response::Refs {
                    head: true,
                    branch: true,
                    symrefs: false,
                })
            };
            assert_eq!(
                request(tip, packet(&[cmd]).as_bytes()),
                if format == Format::Sha1 { all() } else { None }
            );
            for input in [
                packet(&[cmd, &algo]),
                packet(&[cmd, &algo, "agent=my client", "delim"]),
                packet(&[
                    cmd,
                    &algo,
                    "delim",
                    "unborn",
                    "ref-prefix HEAD",
                    "ref-prefix refs/heads/",
                ]),
            ] {
                assert_eq!(request(tip, input.as_bytes()), all());
            }
            let other = if format == Format::Sha1 {
                "object-format=sha256"
            } else {
                "object-format=sha1"
            };
            for bad in [
                packet(&[cmd, other]),
                packet(&[cmd, &algo, "agent="]),
                packet(&[cmd, &algo, "agent=x", "agent=y"]),
                packet(&[cmd, &algo, "agent=a\tb"]),
                packet(&[cmd, &algo, "session-id=1"]),
                packet(&[cmd, &algo, "delim", "unknown"]),
                packet(&["command=fetch", &algo]),
            ] {
                assert!(request(tip, bad.as_bytes()).is_none());
            }
        }
    }

    #[test]
    fn complete_fetch_or_a_negative_ack() {
        for format in [Format::Sha1, Format::Sha256] {
            let id = "1".repeat(format.width() * 2);
            let tip = Tip::from_ref(format, &id, "refs/heads/main").unwrap();
            let algo = format!("object-format={}", format.name());
            let want = format!("want {id}");
            let have = format!("have {id}");
            let command = "command=fetch";
            let input = packet(&[
                command,
                &algo,
                "delim",
                "thin-pack",
                "ofs-delta",
                &want,
                "done",
            ]);
            assert_eq!(request(tip, input.as_bytes()), Some(Response::Pack));
            for i in 0..input.len() {
                assert!(request(tip, input.get(..i).unwrap().as_bytes()).is_none());
            }
            let ask = packet(&[command, &algo, "delim", "ofs-delta", &want, &have]);
            assert_eq!(request(tip, ask.as_bytes()), Some(Response::Nak));
            let complete = packet(&[
                command,
                &algo,
                "delim",
                "ofs-delta",
                "no-progress",
                "include-tag",
                &want,
                &have,
                "done",
            ]);
            assert_eq!(request(tip, complete.as_bytes()), Some(Response::Pack));
            for bad in [
                packet(&[command, &algo, "delim", "ofs-delta", &want]),
                packet(&[command, &algo, "delim", "ofs-delta", &have, &want, "done"]),
                packet(&[command, &algo, "delim", "ofs-delta", "done", &want, &have]),
                packet(&[command, &algo, "delim", "ofs-delta", &want, "have abc"]),
                ask.replace(&have, &format!("have {}", "0".repeat(id.len()))),
                ask.replace(&have, &format!("have {}", "A".repeat(id.len()))),
                packet(&[command, &algo, "delim", &want, "done"]),
                packet(&[command, &algo, "delim", "ofs-delta", &want, "done", &have]),
                packet(&[command, &algo, "delim", "ofs-delta", &want, "have nonsense"]),
                packet(&[command, &algo, &algo, "delim", "ofs-delta", &want, "done"]),
                packet(&["command=push", &algo, "delim"]),
                input.replace(&id, &"2".repeat(id.len())),
                input.replace("ofs-delta", "shallow x"),
                format!("{input}0000"),
            ] {
                assert!(request(tip, bad.as_bytes()).is_none());
            }
        }
    }
}
