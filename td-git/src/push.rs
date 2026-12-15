//! One stateful receive-pack v0 update. The caller frames pkt-lines.
use crate::{pack::Id, Format, Tip, MAX_PAYLOAD};
use core::str;
use td_alloc::format_into;

pub struct Discovery<'a> {
    target: Tip<'a>,
    count: usize,
    failed: bool,
    empty: bool,
    explicit: bool,
    thin: bool,
    tip: Option<Id>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Current,
    Diverged(Option<Id>),
    Send { thin: bool },
}

impl<'a> Discovery<'a> {
    pub fn new(target: Tip<'a>) -> Self {
        Self {
            target,
            count: 0,
            failed: false,
            empty: false,
            explicit: false,
            thin: true,
            tip: None,
        }
    }

    fn capabilities(&mut self, caps: &[u8]) -> Option<()> {
        let mut status = false;
        let mut offsets = false;
        for cap in caps.split(|b| *b == b' ') {
            if cap.is_empty() {
                continue;
            }
            if !cap.iter().all(u8::is_ascii_graphic) {
                return None;
            }
            match cap {
                b"report-status" => status = true,
                b"ofs-delta" => offsets = true,
                b"no-thin" => self.thin = false,
                _ => {
                    if let Some(format) = cap.strip_prefix(b"object-format=") {
                        if self.explicit || self.target.format.name().as_bytes() != format {
                            return None;
                        }
                        self.explicit = true;
                    }
                }
            }
        }
        (status && offsets && (self.explicit || self.target.format == Format::Sha1)).then_some(())
    }

    /// Feed each non-flush packet in order. Discard the exchange on error.
    pub fn advertise(&mut self, packet: &[u8]) -> Option<()> {
        if self.failed {
            return None;
        }
        self.failed = true;
        if self.empty || self.count >= 65_536 || packet.len() > MAX_PAYLOAD {
            return None;
        }
        let line = packet.strip_suffix(b"\n").unwrap_or(packet);
        let line = if self.count == 0 {
            let (refs, caps) = line.split_at_checked(line.iter().position(|b| *b == 0)?)?;
            self.capabilities(caps.get(1..)?)?;
            refs
        } else {
            line
        };
        let (raw, rest) = line.split_at_checked(self.target.format.width() * 2)?;
        let name = rest.strip_prefix(b" ")?;
        if name.is_empty() || name.iter().any(|b| b.is_ascii_control() || *b == b' ') {
            return None;
        }
        if name == b"capabilities^{}" {
            if self.count != 0 || !raw.iter().all(|b| *b == b'0') {
                return None;
            }
            self.empty = true;
        } else {
            let id = Id::from_hex(self.target.format, str::from_utf8(raw).ok()?)?;
            if name == self.target.reference.as_bytes() {
                if self.tip.is_some() {
                    return None;
                }
                self.tip = Some(id);
            }
        }
        self.count += 1;
        self.failed = false;
        Some(())
    }

    /// Decide at the flush. For Send, return the command payload including
    /// LF. For either other action the caller sends only a flush.
    pub fn finish(self, expected: Option<Id>, buf: &mut [u8]) -> Option<(Action, &str)> {
        if self.failed
            || self.count == 0
            || expected.is_some_and(|id| {
                id.as_bytes().len() != self.target.format.width()
                    || id.as_bytes().iter().all(|b| *b == 0)
            })
        {
            return None;
        }
        let target = self.target;
        if self.tip == Some(Id::from_hex(target.format, target.id)?) {
            return Some((Action::Current, ""));
        }
        if self.tip != expected {
            return Some((Action::Diverged(self.tip), ""));
        }
        let old = expected.unwrap_or(match target.format {
            Format::Sha1 => Id::Sha1([0; 20]),
            Format::Sha256 => Id::Sha256([0; 32]),
        });
        let algo = if self.explicit { " object-format=" } else { "" };
        let format = if self.explicit {
            target.format.name()
        } else {
            ""
        };
        let command = format_into(
            buf,
            format_args!(
                "{old} {} {}\0report-status{algo}{format}\n",
                target.id, target.reference
            ),
        )
        .ok()?;
        Some((Action::Send { thin: self.thin }, command))
    }
}

/// The caller must also require the final flush and a successful transport.
pub fn accepted(target: Tip<'_>, unpack: &[u8], status: &[u8]) -> bool {
    let unpack = unpack.strip_suffix(b"\n").unwrap_or(unpack);
    let status = status.strip_suffix(b"\n").unwrap_or(status);
    unpack == b"unpack ok" && status.strip_prefix(b"ok ") == Some(target.reference.as_bytes())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const MAIN: &str = "refs/heads/main";
    const CAPS: &str = "\0report-status ofs-delta agent=git/2.56.0";

    fn target() -> Tip<'static> {
        Tip::from_ref(Format::Sha1, B, MAIN).unwrap()
    }

    #[test]
    fn decide_only_on_the_exact_branch() {
        let mut buf = [0; 512];
        let old = Id::from_hex(Format::Sha1, A);
        for (name, expected, want) in [
            (MAIN, old, Action::Send { thin: false }),
            (MAIN, None, Action::Diverged(old)),
            ("refs/heads/main2", old, Action::Diverged(None)),
            ("refs/heads/main2", None, Action::Send { thin: false }),
        ] {
            let mut d = Discovery::new(target());
            d.advertise(format!("{B} refs/tags/tag{CAPS} no-thin\n").as_bytes())
                .unwrap();
            d.advertise(format!("{A} {name}").as_bytes()).unwrap();
            let (action, command) = d.finish(expected, &mut buf).unwrap();
            assert_eq!(action, want);
            if matches!(want, Action::Send { .. }) {
                assert!(!command.contains("object-format="));
                assert_eq!(
                    Tip::from_push(Format::Sha1, expected, command.as_bytes()),
                    Some(target())
                );
            } else {
                assert!(command.is_empty());
            }
        }
        let mut d = Discovery::new(target());
        d.advertise(format!("{B} {MAIN}{CAPS}").as_bytes()).unwrap();
        assert_eq!(d.finish(old, &mut buf), Some((Action::Current, "")));
    }

    #[test]
    fn empty_and_explicit_formats() {
        for format in [Format::Sha1, Format::Sha256] {
            let id = "a".repeat(format.width() * 2);
            let zero = "0".repeat(id.len());
            let target = Tip::from_ref(format, &id, MAIN).unwrap();
            let line = format!(
                "{zero} capabilities^{{}}{CAPS} object-format={}",
                format.name()
            );
            let mut d = Discovery::new(target);
            d.advertise(line.as_bytes()).unwrap();
            let mut buf = [0; 512];
            let (action, command) = d.finish(None, &mut buf).unwrap();
            assert_eq!(action, Action::Send { thin: true });
            assert_eq!(
                Tip::from_push(format, None, command.as_bytes()),
                Some(target)
            );
            let mut d = Discovery::new(target);
            d.advertise(line.as_bytes()).unwrap();
            assert_eq!(d.advertise(format!("{id} {MAIN}").as_bytes()), None);
            let mut d = Discovery::new(target);
            d.advertise(line.as_bytes()).unwrap();
            assert!(d.finish(None, &mut []).is_none());
        }
    }

    #[test]
    fn reject_ambiguous_or_incomplete_input() {
        assert!(Discovery::new(target()).finish(None, &mut []).is_none());
        for line in [
            format!("{A} {MAIN}"),
            format!("{A} {MAIN}\0report-status"),
            format!("{A} {MAIN}\0ofs-delta report-status-v2"),
            format!("{A} {MAIN}{CAPS} object-format=sha256"),
            format!("{A} {MAIN}{CAPS} object-format=sha1 object-format=sha1"),
            format!("{A} {MAIN}{CAPS}\0agent=git"),
            format!("{A} {MAIN}\n{CAPS}"),
            format!("{} {MAIN}{CAPS}", "0".repeat(40)),
            format!("{A} {MAIN}{CAPS} {}", "x".repeat(MAX_PAYLOAD)),
        ] {
            assert_eq!(Discovery::new(target()).advertise(line.as_bytes()), None);
        }
        for line in [
            format!("{B} {MAIN}"),
            format!("{A} other{CAPS}"),
            "ERR refused".into(),
        ] {
            let mut d = Discovery::new(target());
            d.advertise(format!("{A} {MAIN}{CAPS}").as_bytes()).unwrap();
            assert_eq!(d.advertise(line.as_bytes()), None);
        }
        assert!(accepted(target(), b"unpack ok\n", b"ok refs/heads/main\n"));
        assert!(!accepted(target(), b"unpack failed", b"ok refs/heads/main"));
        assert!(!accepted(target(), b"unpack ok", b"ok refs/heads/main2"));
        assert!(!accepted(
            target(),
            b"unpack ok",
            b"ng refs/heads/main denied"
        ));
    }

    #[test]
    fn discovery_cannot_continue_or_finish_after_failure() {
        let mut buf = [0; 512];
        let mut d = Discovery::new(target());
        let ad = format!("{B} {MAIN}\0 report-status  ofs-delta ");
        d.advertise(ad.as_bytes()).unwrap();
        assert_eq!(d.finish(None, &mut buf), Some((Action::Current, "")));
        for old in [Id::Sha256([1; 32]), Id::Sha1([0; 20])] {
            let mut d = Discovery::new(target());
            d.advertise(ad.as_bytes()).unwrap();
            assert_eq!(d.finish(Some(old), &mut buf), None);
        }
        let misplaced = format!("{A} capabilities^{{}}");
        for packet in [ad.as_bytes(), misplaced.as_bytes(), b"ERR"] {
            let mut d = Discovery::new(target());
            d.advertise(ad.as_bytes()).unwrap();
            assert_eq!(d.advertise(packet), None);
            assert_eq!(d.finish(None, &mut buf), None);
        }
        let mut d = Discovery::new(target());
        assert_eq!(d.advertise(format!("{misplaced}{CAPS}").as_bytes()), None);
        assert_eq!(d.advertise(ad.as_bytes()), None);
        let mut d = Discovery::new(target());
        d.advertise(ad.as_bytes()).unwrap();
        let unrelated = format!("{A} .have");
        for _ in 1..65_536 {
            d.advertise(unrelated.as_bytes()).unwrap();
        }
        assert_eq!(d.advertise(unrelated.as_bytes()), None);
        assert_eq!(d.finish(None, &mut buf), None);
        assert!(!accepted(target(), b"unpack ok\n\n", b"ok refs/heads/main"));
        assert!(!accepted(
            target(),
            b"unpack ok",
            b"ok refs/heads/main extra"
        ));
        assert!(!accepted(target(), b"", b""));
    }
}
