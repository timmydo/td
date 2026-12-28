//! The one grammar of `td-mux://HOST/SESSION` and of the two names in it
//! (DESIGN.md, "A link to a session"). Every program that handles such a link
//! compiles this file, so none admits what another refuses.

/// What a link starts with, in this case only.
pub const SCHEME: &str = "td-mux://";
/// A host's name is shown whole on one line where the person is asked.
pub const HOST_BYTES: usize = 64;
/// A session's socket path must fit Linux's limit.
pub const TASK_BYTES: usize = 32;

/// The machine and the session a link names, and nothing else.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Target<'a> {
    pub host: &'a str,
    /// None is a plain login.
    pub session: Option<&'a str>,
}

impl<'a> Target<'a> {
    pub fn new(host: &'a str, session: Option<&'a str>) -> Option<Self> {
        (self::host(host) && session.is_none_or(task)).then_some(Self { host, session })
    }

    /// Reads a whole link. Nothing is decoded, trimmed or put right.
    pub fn parse(link: &'a str) -> Option<Self> {
        let names = link.strip_prefix(SCHEME)?;
        match names.split_once('/') {
            Some((host, session)) => Self::new(host, Some(session)),
            None => Self::new(names, None),
        }
    }
}

/// A task is a single ordinary filename and safe to print in a listing. It is
/// also one plain word to every login shell: nothing here is special to one,
/// and it cannot be an option.
pub fn task(name: &str) -> bool {
    name.len() <= TASK_BYTES && plain(name)
}

/// A name an ssh configuration can give a machine, never an option of ssh's.
pub fn host(name: &str) -> bool {
    name.len() <= HOST_BYTES && plain(name)
}

fn plain(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

// Beside this file, so that each program that compiles it runs the table.
#[cfg(test)]
#[path = "link_table.rs"]
mod table;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_is_two_plain_names_or_nothing() {
        for (link, host, session) in table::ADMITTED {
            let target = Some(Target {
                host,
                session: *session,
            });
            assert_eq!(Target::parse(link), target, "{link}");
            assert_eq!(Target::new(host, *session), target, "{link}");
        }
        for link in table::REFUSED {
            assert_eq!(Target::parse(link), None, "{link:?}");
        }
    }

    #[test]
    fn a_name_is_as_long_as_it_may_be_and_no_longer() {
        let long = "a".repeat(HOST_BYTES + 1);
        assert!(host(&long[1..]) && !host(&long));
        assert!(task(&long[..TASK_BYTES]) && !task(&long[..=TASK_BYTES]));
    }
}
