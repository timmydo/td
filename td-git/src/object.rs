//! Structural Git object parsing. Paths and messages stay byte strings.
use crate::pack::{Error, Id, Kind};
use crate::Format;
use td_alloc::{push_in, Reservations};
use td_std::vec::Vec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    pub kind: Kind,
    pub id: Id,
}

fn split(data: &[u8], separator: u8) -> Option<(&[u8], &[u8])> {
    let at = data.iter().position(|b| *b == separator)?;
    let (left, rest) = data.split_at_checked(at)?;
    Some((left, rest.get(1..)?))
}

fn line<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (field, rest) = split(data, b'\n')?;
    *data = rest;
    (!field.contains(&0)).then_some(field)
}

fn oid(format: Format, text: &[u8]) -> Option<Id> {
    Id::from_hex(format, core::str::from_utf8(text).ok()?)
}

fn identity(data: &[u8]) -> Option<()> {
    let (name, rest) = split(data, b'<')?;
    let (mail, rest) = split(rest, b'>')?;
    let (seconds, zone) = split(rest.strip_prefix(b" ")?, b' ')?;
    if !name.ends_with(b" ")
        || name.contains(&b'>')
        || mail.contains(&b'<')
        || !seconds.iter().all(u8::is_ascii_digit)
        || seconds.len() > 1 && seconds.starts_with(b"0")
        || !matches!(zone, [b'+' | b'-', digits @ ..] if digits.len() == 4 && digits.iter().all(u8::is_ascii_digit))
    {
        return None;
    }
    core::str::from_utf8(seconds).ok()?.parse::<i64>().ok()?;
    Some(())
}

fn message<'a>(mut data: &'a [u8], reserved: &[&[u8]]) -> Option<&'a [u8]> {
    let mut continuation = false;
    loop {
        let field = line(&mut data)?;
        if field.is_empty() {
            return Some(data);
        }
        if field.starts_with(b" ") && continuation {
            continue;
        }
        let (key, _) = split(field, b' ')?;
        if key.is_empty() || !key.iter().all(u8::is_ascii_graphic) || reserved.contains(&key) {
            return None;
        }
        continuation = true;
    }
}

/// An explicit committer identity and timestamp for a new commit.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Committer<'a>(pub(crate) &'a [u8]);

impl<'a> Committer<'a> {
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() > 1024 || bytes.iter().any(u8::is_ascii_control) {
            return None;
        }
        identity(bytes)?;
        let (name, tail) = split(bytes, b'<')?;
        let (mail, _) = split(tail, b'>')?;
        if name.trim_ascii().is_empty() || mail.trim_ascii().is_empty() {
            return None;
        }
        Some(Self(bytes))
    }
}

#[derive(Debug)]
pub struct Commit<'a> {
    pub tree: Id,
    pub author: &'a [u8],
    pub committer: &'a [u8],
    pub message: &'a [u8],
    pub(crate) extra_headers: bool,
    parents: &'a [u8],
    format: Format,
}

impl<'a> Commit<'a> {
    pub fn parse(format: Format, mut data: &'a [u8]) -> Option<Self> {
        let tree = oid(format, line(&mut data)?.strip_prefix(b"tree ")?)?;
        let start = data;
        while data.starts_with(b"parent ") {
            oid(format, line(&mut data)?.strip_prefix(b"parent ")?)?;
        }
        let parents = start.get(..start.len() - data.len())?;
        let author = line(&mut data)?.strip_prefix(b"author ")?;
        identity(author)?;
        let committer = line(&mut data)?.strip_prefix(b"committer ")?;
        identity(committer)?;
        let extra_headers = !data.starts_with(b"\n");
        let message = message(data, &[b"tree", b"parent", b"author", b"committer"])?;
        Some(Self {
            tree,
            extra_headers,
            parents,
            format,
            author,
            committer,
            message,
        })
    }

    /// When it was committed, in seconds.
    pub fn committed(&self) -> i64 {
        let time = self.committer.rsplit(|b| *b == b' ').nth(1);
        let time = time.and_then(|t| core::str::from_utf8(t).ok());
        // Parsing the commit checked it.
        time.and_then(|t| t.parse().ok()).unwrap_or_default()
    }

    pub fn parents(&self) -> impl Iterator<Item = Id> + '_ {
        self.parents
            .chunks_exact(self.format.width() * 2 + 8)
            .filter_map(|line| {
                oid(
                    self.format,
                    line.strip_prefix(b"parent ")?.strip_suffix(b"\n")?,
                )
            })
    }
}

#[derive(Debug)]
pub struct Tag<'a> {
    pub target: Link,
    pub name: &'a [u8],
    pub message: &'a [u8],
}

impl<'a> Tag<'a> {
    pub fn parse(format: Format, mut data: &'a [u8]) -> Option<Self> {
        let id = oid(format, line(&mut data)?.strip_prefix(b"object ")?)?;
        let kind = match line(&mut data)?.strip_prefix(b"type ")? {
            b"commit" => Kind::Commit,
            b"tree" => Kind::Tree,
            b"tag" => Kind::Tag,
            b"blob" => Kind::Blob,
            _ => return None,
        };
        let name = line(&mut data)?.strip_prefix(b"tag ")?;
        if name.is_empty() || name.iter().any(|b| b.is_ascii_control() || *b == b' ') {
            return None;
        }
        if data.starts_with(b"tagger ") {
            identity(line(&mut data)?.strip_prefix(b"tagger ")?)?;
        }
        let message = message(data, &[b"object", b"type", b"tag", b"tagger"])?;
        Some(Self {
            target: Link { id, kind },
            name,
            message,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Directory,
    File,
    Executable,
    Symlink,
    Gitlink,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct TreeEntry<'a> {
    pub name: &'a [u8],
    pub mode: Mode,
    pub id: Id,
}

pub(crate) fn valid_component(name: &[u8]) -> bool {
    !matches!(name, b"" | b"." | b"..")
        && !name.contains(&b'/')
        && !name.contains(&0)
        && !name.eq_ignore_ascii_case(b".git")
}

impl<'a> TreeEntry<'a> {
    pub(crate) fn read(format: Format, data: &mut &'a [u8]) -> Option<Self> {
        let (mode, tail) = split(data, b' ')?;
        let mode = match mode {
            b"40000" => Mode::Directory,
            b"100644" => Mode::File,
            b"100755" => Mode::Executable,
            b"120000" => Mode::Symlink,
            b"160000" => Mode::Gitlink,
            _ => return None,
        };
        let (name, mut tail) = split(tail, 0)?;
        if !valid_component(name) {
            return None;
        }
        let id = Id::read(format, &mut tail).ok()?;
        if id.as_bytes().iter().all(|b| *b == 0) {
            return None;
        }
        *data = tail;
        Some(Self { name, mode, id })
    }

    pub(crate) fn key(self) -> impl Iterator<Item = u8> + 'a {
        self.name
            .iter()
            .copied()
            .chain((self.mode == Mode::Directory).then_some(b'/'))
    }

    pub fn link(self) -> Option<Link> {
        let kind = match self.mode {
            Mode::Directory => Kind::Tree,
            Mode::Gitlink => return None,
            _ => Kind::Blob,
        };
        Some(Link { kind, id: self.id })
    }
}

/// Visit entries in Git order. Reuse the prefix stack across trees.
/// Discard partial results on any error.
pub fn tree<'a>(
    admission: &impl Reservations,
    prefixes: &mut Vec<usize>,
    format: Format,
    mut data: &'a [u8],
    mut visit: impl FnMut(TreeEntry<'a>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut previous: Option<TreeEntry<'_>> = None;
    prefixes.clear();
    while !data.is_empty() {
        let entry = TreeEntry::read(format, &mut data).ok_or(Error::Malformed(Kind::Tree))?;
        if let Some(p) = previous {
            if p.key().cmp(entry.key()) != core::cmp::Ordering::Less {
                return Err(Error::Malformed(Kind::Tree));
            }
            // Between file 'a' and directory 'a/' every name starts
            // with 'a' and a byte below '/'. Such prefixes nest.
            while let Some(&len) = prefixes.last() {
                let prefix = p.name.get(..len).ok_or(Error::Malformed(Kind::Tree))?;
                match entry.name.strip_prefix(prefix) {
                    Some([]) => return Err(Error::Malformed(Kind::Tree)),
                    Some([next, ..]) if *next < b'/' => break,
                    _ => {
                        prefixes.pop();
                    }
                }
            }
        }
        if entry.mode != Mode::Directory {
            push_in(admission, prefixes, entry.name.len())?;
        }
        visit(entry)?;
        previous = Some(entry);
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    const OID: &str = "0101010101010101010101010101010101010101";
    const WHO: &str = "A <a@example.invalid> 1696588287 -0700";

    #[test]
    fn explicit_committer_requires_a_bounded_single_line() {
        let tail = " <t> 1 -0700";
        let s = format!("{}{tail}", "a".repeat(1024 - tail.len()));
        assert!(Committer::parse(s.as_bytes()).is_some());
        assert!(Committer::parse(format!("b{s}").as_bytes()).is_none());
        assert!(Committer::parse("José <t> 1 -0700".as_bytes()).is_some());
        for bad in [
            " <t> 1 +0000",
            "A <> 1 +0000",
            "A < > 1 +0000",
            "A\tB <t> 1 +0000",
            "A <t> 1 +0000\x7f",
            "A\0 <t> 1 +0000",
        ] {
            assert!(Committer::parse(bad.as_bytes()).is_none());
        }
    }

    #[test]
    fn merge_parents_and_multiline_headers() {
        let other = "02".repeat(20);
        let head =
            format!("tree {OID}\nparent {OID}\nparent {other}\nauthor {WHO}\ncommitter {WHO}\n");
        let mut bytes =
            format!("{head}gpgsig first\n continuation\n \n last\n\nmessage\n").into_bytes();
        bytes.push(255);
        let commit = Commit::parse(Format::Sha1, &bytes).unwrap();
        assert_eq!(commit.tree, Id::Sha1([1; 20]));
        assert_eq!(commit.author, WHO.as_bytes());
        assert_eq!(commit.committer, WHO.as_bytes());
        assert_eq!(commit.message, b"message\n\xff");
        assert!(commit.parents().eq([Id::Sha1([1; 20]), Id::Sha1([2; 20])]));
        for bad in [
            head.clone(),
            format!("{head}parent {OID}\n\n"),
            format!("{head}author {WHO}\n\n"),
            format!("{head} signature\n\n"),
            format!("{head}encoding utf\0-8\n\n"),
            format!("{head}\n").replace(WHO, "a b"),
            format!("{head}\n").replace("-0700", "-07"),
            format!("{head}\n").replace(OID, &"0".repeat(40)),
            format!("{head}\n").replace(OID, "123"),
        ] {
            assert!(
                Commit::parse(Format::Sha1, bad.as_bytes()).is_none(),
                "{bad}"
            );
        }
    }

    #[test]
    fn tags_require_an_explicit_type_and_matching_width() {
        let id = "ab".repeat(32);
        let raw = format!("object {id}\ntype commit\ntag v1\ntagger {WHO}\n\nrelease");
        let tag = Tag::parse(Format::Sha256, raw.as_bytes()).unwrap();
        assert_eq!(
            tag.target,
            Link {
                kind: Kind::Commit,
                id: Id::Sha256([0xab; 32])
            }
        );
        assert_eq!(tag.name, b"v1");
        assert_eq!(tag.message, b"release");
        assert!(Tag::parse(Format::Sha1, raw.as_bytes()).is_none());
        for bad in [
            raw.replace("type commit", "type delta"),
            raw.replace("tag v1", "tag "),
            raw.replace(WHO, "bad"),
        ] {
            assert!(Tag::parse(Format::Sha256, bad.as_bytes()).is_none());
        }
    }

    #[test]
    fn tree_order_modes_and_names_are_byte_oriented() {
        let admission = Alloc::UNLIMITED;
        let parse = |entries: &[&[u8]]| {
            let mut raw = Vec::new();
            for e in entries {
                raw.extend(*e);
                raw.push(0);
                raw.extend([1; 20]);
            }
            let mut links = Vec::new();
            tree(&admission, &mut Vec::new(), Format::Sha1, &raw, |entry| {
                links.push(entry.link().map(|l| l.kind));
                Ok(())
            })?;
            Ok::<_, Error>(links)
        };
        assert_eq!(
            parse(&[
                b"100644 a.c",
                b"40000 a",
                b"100755 binary",
                b"120000 link",
                b"160000 sub",
                b"100644 \xff"
            ])
            .unwrap(),
            [
                Some(Kind::Blob),
                Some(Kind::Tree),
                Some(Kind::Blob),
                Some(Kind::Blob),
                None,
                Some(Kind::Blob)
            ]
        );
        assert!(parse(&[b"100644 a", b"100644 a.c", b"40000 a"]).is_err());
        assert!(parse(&[b"100644 a", b"100644 a.", b"100644 a..", b"40000 a"]).is_err());
        assert!(parse(&[b"100644 a", b"40000 a.", b"40000 a"]).is_err());
        assert!(parse(&[b"100644 a", b"100644 a.", b"40000 b"]).is_ok());
        assert!(parse(&[b"40000 a", b"100644 a.c"]).is_err());
        assert!(parse(&[b"100644 b", b"100755 b"]).is_err());
        for bad in [
            &b"100644 "[..],
            b"100644 a/b",
            b"40000 ..",
            b"100644 .GiT",
            b"100644 .",
            b"040000 a",
            b"100777 a",
        ] {
            assert!(parse(&[bad]).is_err());
        }
        for bad in [
            b"100644 a\0".to_vec(),
            [&b"100644 a\0"[..], &[0; 20]].concat(),
        ] {
            assert!(tree(&admission, &mut Vec::new(), Format::Sha1, &bad, |_| Ok(())).is_err());
        }
    }
}
