//! Delegated SSH keys: the role grammar, Ed25519 public keys and the
//! authorized_keys lines derived from the store. No I/O here.
use std::fmt;
use td_primitives::sha::{Digest, Sha256};

/// The most delegated keys a store holds, which bounds the derived file
/// well inside td-sshd's 256 KiB key file limit.
pub(crate) const MAX_KEYS: usize = 512;
const MAX_NAME: usize = 64;
const MAX_LABEL: usize = 64;
/// The longest role: `retry NAME TICKET JOB canceled`.
pub(crate) const MAX_ROLE: usize = 6 + MAX_NAME + 1 + 64 + 1 + 64 + 1 + 8;
const WIRE: &[u8; 19] = b"\0\0\0\x0bssh-ed25519\0\0\0\x20";
const PREFIX: &str = "restrict,command=\"";

pub(crate) fn atom(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

// Builder name syntax, as login checks it.
fn name(s: &str) -> bool {
    atom(s) && s.len() <= MAX_NAME && s.starts_with(|c: char| c.is_ascii_alphanumeric())
}

/// A ready retry's bound name, ticket, job and observed state.
pub(crate) fn retry(role: &str) -> Option<[&str; 4]> {
    let mut args = role.strip_prefix("retry ")?.split(' ');
    let (name_, ticket, job, state) = (args.next()?, args.next()?, args.next()?, args.next()?);
    let digest =
        |s: &str| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (args.next().is_none()
        && name(name_)
        && digest(ticket)
        && digest(job)
        && matches!(state, "running" | "fail" | "canceled"))
    .then_some([name_, ticket, job, state])
}

/// The display title and name of a delegated role, or `None` outside
/// the grammar. An agent role names the agent alone.
pub(crate) fn delegation(role: &str) -> Option<(&'static str, &str)> {
    let mut words = role.split(' ');
    match (words.next()?, words.next(), words.next()) {
        ("agent", Some(n), None) if name(n) => Some(("Agent", n)),
        ("builder", Some(n), None) if name(n) => Some(("Ready builder", n)),
        ("worker", Some(n), None) if name(n) => Some(("Check worker", n)),
        ("reviewer", Some(n), None) if name(n) => Some(("Reviewer", n)),
        ("reader", None, None) => Some(("Read main", "")),
        ("backup", None, None) => Some(("Backup export", "All submissions and reports")),
        ("retry", ..) => retry(role).map(|[n, ..]| ("Retry one job", n)),
        _ => None,
    }
}

/// How many words a role starting with `first` takes.
fn role_words(first: &str) -> Option<usize> {
    match first {
        "agent" | "builder" | "worker" | "reviewer" => Some(2),
        "reader" | "backup" => Some(1),
        "retry" => Some(5),
        _ => None,
    }
}

/// An optional key label: a short word of name characters, `@`, `:` or `+`.
pub(crate) fn label(s: &str) -> bool {
    s.len() <= MAX_LABEL
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-@:+".contains(&b))
}

/// An Ed25519 public key, as its 32-byte point.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Key(pub [u8; 32]);

impl Key {
    /// The key whose OpenSSH wire blob `text` spells in padded base64.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut blob = [0; 51];
        if td_encoding::from_base64_into(text.as_bytes(), &mut blob)? != blob.len() {
            return None;
        }
        let point = blob.strip_prefix(WIRE)?;
        Some(Self(point.try_into().ok()?))
    }

    fn blob(&self) -> [u8; 51] {
        let mut blob = [0; 51];
        let (wire, point) = blob.split_at_mut(WIRE.len());
        wire.copy_from_slice(WIRE);
        point.copy_from_slice(&self.0);
        blob
    }

    /// The SHA-256 digest `ssh-keygen -l` prints.
    pub(crate) fn digest(&self) -> [u8; 32] {
        Sha256::digest(&self.blob())
    }

    pub(crate) fn base64<'a>(&self, buf: &'a mut [u8; 68]) -> Option<&'a str> {
        td_encoding::base64_into(&self.blob(), buf)?;
        std::str::from_utf8(buf).ok()
    }
}

/// `SHA256:` and the unpadded base64 of a digest, as `ssh-keygen -l`.
pub(crate) struct Fingerprint(pub [u8; 32]);

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0; 44];
        td_encoding::base64_into(&self.0, &mut buf).ok_or(fmt::Error)?;
        let text = std::str::from_utf8(&buf).map_err(|_| fmt::Error)?;
        write!(f, "SHA256:{}", text.trim_end_matches('='))
    }
}

/// What `remove-key` names: a key or its fingerprint.
pub(crate) enum Selector {
    Key(Key),
    Digest([u8; 32]),
}

impl Selector {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let Some(fingerprint) = text.strip_prefix("SHA256:") else {
            return Key::parse(text).map(Self::Key);
        };
        let mut padded = [b'='; 44];
        padded.get_mut(..43)?.copy_from_slice(
            fingerprint
                .as_bytes()
                .get(..43)
                .filter(|_| fingerprint.len() == 43)?,
        );
        let mut digest = [0; 32];
        (td_encoding::from_base64_into(&padded, &mut digest)? == 32).then_some(Self::Digest(digest))
    }

    pub(crate) fn matches(&self, key: &Key) -> bool {
        match self {
            Self::Key(k) => k == key,
            Self::Digest(d) => *d == key.digest(),
        }
    }
}

/// `add-key` words: ROLE... [ssh-ed25519] KEY [LABEL]. One trailing empty
/// word, as an empty key comment leaves, is ignored. The role is joined
/// into `buf`.
pub(crate) fn add_request<'a, 'w>(
    words: &[&'w str],
    buf: &'a mut [u8; MAX_ROLE],
) -> Option<(&'a str, Key, &'w str)> {
    let words = match words.split_last() {
        Some((&"", rest)) => rest,
        _ => words,
    };
    let count = role_words(words.first()?)?;
    let (role, rest) = words.split_at_checked(count)?;
    let mut len = 0usize;
    for (i, word) in role.iter().enumerate() {
        let sep = usize::from(i > 0);
        let end = len.checked_add(sep)?.checked_add(word.len())?;
        let dst = buf.get_mut(len..end)?;
        let (space, text) = dst.split_at_mut(sep);
        space.fill(b' ');
        text.copy_from_slice(word.as_bytes());
        len = end;
    }
    let role = std::str::from_utf8(buf.get(..len)?).ok()?;
    delegation(role)?;
    let rest = match rest.split_first() {
        Some((&"ssh-ed25519", rest)) => rest,
        _ => rest,
    };
    let (key, label_) = match rest {
        [key] => (*key, ""),
        [key, l] if !l.is_empty() && label(l) => (*key, *l),
        _ => return None,
    };
    Some((role, Key::parse(key)?, label_))
}

/// A line the replaced whole-file command installed, as the role this
/// table stores and its key. `agent NAME GRANT` becomes `agent NAME`:
/// the grant is now looked up at login.
pub(crate) fn import_line(line: &str) -> Option<(&str, Key)> {
    let (role, rest) = line.strip_prefix(PREFIX)?.split_once("\" ")?;
    let mut fields = rest.split(' ');
    if fields.next()? != "ssh-ed25519" {
        return None;
    }
    let key = Key::parse(fields.next()?)?;
    let role = match role.strip_prefix("agent ").map(|rest| rest.split_once(' ')) {
        Some(Some((agent, grant))) if atom(grant) => role.get(..6 + agent.len())?,
        Some(Some(_)) => return None,
        _ => role,
    };
    delegation(role)?;
    Some((role, key))
}

/// The derived authorized_keys line for one row: restricted to its role's
/// forced command, which td-forge dispatches as td-git's login shell.
pub(crate) struct Line<'a>(pub &'a str, pub Key);

impl fmt::Display for Line<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0; 68];
        let key = self.1.base64(&mut buf).ok_or(fmt::Error)?;
        writeln!(f, "{PREFIX}{}\" ssh-ed25519 {key}", self.0)
    }
}

/// A store time, milliseconds since the Unix epoch, in UTC to the second.
pub(crate) struct Utc(pub i64);

impl fmt::Display for Utc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.0.div_euclid(1000);
        let (days, rest) = (secs.div_euclid(86400), secs.rem_euclid(86400));
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        write!(
            f,
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
            rest / 3600,
            rest / 60 % 60,
            rest % 60
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    // ssh-keygen -lf prints SHA256:RXm/ruZ0eTzRXKwi1AQEDynB0VgHQ2ac9KPSFdf/YnA.
    const KEY: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB";
    const PRINT: &str = "SHA256:RXm/ruZ0eTzRXKwi1AQEDynB0VgHQ2ac9KPSFdf/YnA";

    #[test]
    fn keys_round_trip_and_fingerprint_as_ssh_keygen() {
        let key = Key::parse(KEY).unwrap();
        assert_eq!(key.0, [1; 32]);
        assert_eq!(key.base64(&mut [0; 68]).unwrap(), KEY);
        assert_eq!(Fingerprint(key.digest()).to_string(), PRINT);
        for selector in [KEY, PRINT] {
            assert!(Selector::parse(selector).unwrap().matches(&key));
        }
        assert!(!Selector::parse(PRINT).unwrap().matches(&Key([2; 32])));
        for bad in [
            "",
            "AAAA",
            &KEY.replace("AAAAC3", "AAAAA3"),
            &format!("{KEY}="),
            &KEY[..KEY.len() - 1],
            "SHA256:",
            &format!("{PRINT}="),
            &PRINT[..PRINT.len() - 1],
            &PRINT.replace("RXm", "RX-"),
        ] {
            assert!(Selector::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn add_requests_follow_the_role_grammar() {
        let mut buf = [0; MAX_ROLE];
        let digest = "a".repeat(64);
        let retry = ["retry", "laptop", &digest, &digest, "fail", KEY];
        let (role, key, label_) = add_request(&retry, &mut buf).unwrap();
        assert_eq!(role, format!("retry laptop {digest} {digest} fail"));
        assert_eq!((key.0, label_), ([1; 32], ""));
        // The longest role fits: a full-length name retrying a lost job.
        let name = "n".repeat(MAX_NAME);
        let lost = ["retry", &name, &digest, &digest, "canceled", KEY];
        let (role, _, _) = add_request(&lost, &mut buf).unwrap();
        assert_eq!(role.len(), MAX_ROLE);
        for (words, role, label_) in [
            (&["agent", "t14s", KEY][..], "agent t14s", ""),
            (&["agent", "t14s", "ssh-ed25519", KEY, ""], "agent t14s", ""),
            (
                &["agent", "t14s", KEY, "claude@t14s"],
                "agent t14s",
                "claude@t14s",
            ),
            (&["reader", KEY], "reader", ""),
            (&["backup", "ssh-ed25519", KEY, "vault"], "backup", "vault"),
            (&["builder", "b1", KEY], "builder b1", ""),
            (&["worker", "w.1", KEY], "worker w.1", ""),
            (&["reviewer", "critic", KEY], "reviewer critic", ""),
        ] {
            let mut buf = [0; MAX_ROLE];
            let parsed = add_request(words, &mut buf).unwrap();
            assert_eq!((parsed.0, parsed.2), (role, label_), "{words:?}");
        }
        let long = "n".repeat(65);
        for bad in [
            &[][..],
            &["agent", KEY],
            &["advisor", "critic", KEY],
            &["agent", "t14s", "1.abc", KEY],
            &["agent", "../x", KEY],
            &["agent", "-x", KEY],
            &["builder", ".b", KEY],
            &["agent", &long, KEY],
            &["operator", KEY],
            &["reader", "x", KEY],
            &["builder", "b", KEY, "a b"],
            &["builder", "b", KEY, "label", "extra"],
            &["builder", "b", KEY, "", ""],
            &["builder", "b", "ssh-rsa", KEY],
            &["builder", "b", "AAAA"],
            &["retry", "b", "t", "j", "fail", KEY],
        ] {
            let mut buf = [0; MAX_ROLE];
            assert!(add_request(bad, &mut buf).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn imported_agent_lines_drop_the_grant() {
        let epoch = "0".repeat(32);
        let line = format!("restrict,command=\"agent alpha 3.{epoch}\" ssh-ed25519 {KEY}");
        assert_eq!(import_line(&line), Some(("agent alpha", Key([1; 32]))));
        let line = format!("restrict,command=\"builder b1\" ssh-ed25519 {KEY} comment");
        assert_eq!(import_line(&line), Some(("builder b1", Key([1; 32]))));
        let line = format!("restrict,command=\"agent alpha\" ssh-ed25519 {KEY}");
        assert_eq!(import_line(&line), Some(("agent alpha", Key([1; 32]))));
        for bad in [
            format!("restrict,command=\"agent alpha 1.a b\" ssh-ed25519 {KEY}"),
            format!("restrict,command=\"agent alpha 1/a\" ssh-ed25519 {KEY}"),
            format!("restrict,command=\"operator\" ssh-ed25519 {KEY}"),
            format!("restrict,command=\"reader\" ssh-rsa {KEY}"),
            format!("command=\"reader\" ssh-ed25519 {KEY}"),
            "restrict,command=\"reader\" ssh-ed25519 AAAA".to_string(),
            format!("restrict,command=\"agent a b c\" ssh-ed25519 {KEY}"),
        ] {
            assert!(import_line(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn derived_lines_keep_restrict_and_the_forced_role() {
        let line = Line("agent t14s", Key([1; 32])).to_string();
        assert_eq!(
            line,
            format!("restrict,command=\"agent t14s\" ssh-ed25519 {KEY}\n")
        );
        assert_eq!(
            import_line(line.trim_end()),
            Some(("agent t14s", Key([1; 32])))
        );
    }

    #[test]
    fn store_times_print_in_utc() {
        assert_eq!(Utc(0).to_string(), "1970-01-01T00:00:00Z");
        assert_eq!(Utc(951_782_400_999).to_string(), "2000-02-29T00:00:00Z");
        assert_eq!(Utc(1_797_735_845_000).to_string(), "2026-12-20T03:04:05Z");
        assert_eq!(Utc(-1000).to_string(), "1969-12-31T23:59:59Z");
    }

    #[test]
    fn labels_are_short_words() {
        assert!(label("") && label("claude@t14s") && label(&"x".repeat(64)));
        for bad in ["a b", "a\"b", "a,b", "é", &"x".repeat(65)] {
            assert!(!label(bad), "{bad}");
        }
    }
}
