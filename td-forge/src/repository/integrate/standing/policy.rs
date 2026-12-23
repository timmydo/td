//! The reviewed rules that bound what may land after an approval
//! (DESIGN.md, "Landing policy"). Read only from protected main.
use super::*;
use td_git::object::Mode;
use td_git::pack;

pub(in crate::repository::integrate) const NAME: &str = "auto-land.policy";
const HEADER: &str = "auto-land 1";
const MAX_BYTES: usize = 64 << 10;
const MAX_LIMIT: u64 = 10_000;

/// `Open` lets a change land; any other rule sends it back to the owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule<'a> {
    /// The root's file or directory of this name may change. Any entry of
    /// the root without this rule is reserved, a new one included.
    Open(&'a str),
    /// This file, or everything below this directory.
    Path(&'a str),
    /// A path component with exactly this name.
    Name(&'a str),
    /// A path component containing this text.
    Part(&'a str),
    /// A changed line containing this text.
    Text(&'a str),
    /// A file with this suffix holding this whole word on either side.
    Word(&'a str, &'a str),
}

/// A validated policy, whose rules are read from its text on use.
#[derive(Clone, Copy, Debug)]
pub(super) struct Policy<'a> {
    pub(super) limit: u64,
    text: &'a str,
}

/// A line's content, or nothing for a comment or a blank line.
fn content(line: &str) -> Option<&str> {
    (!line.is_empty() && !line.starts_with('#')).then_some(line)
}

fn rule(line: &str) -> Option<Rule<'_>> {
    let (kind, value) = line.split_once(' ')?;
    // Rules are literal, so a stray space must not silently change one.
    if value.is_empty() || value.trim() != value || value.contains(char::is_control) {
        return None;
    }
    let component = |s: &str| !s.contains(['/', ' ']) && !matches!(s, "" | "." | "..");
    match kind {
        "open" => component(value).then_some(Rule::Open(value)),
        "path" => value.split('/').all(component).then_some(Rule::Path(value)),
        "name" => component(value).then_some(Rule::Name(value)),
        "part" => component(value).then_some(Rule::Part(value)),
        "text" => Some(Rule::Text(value)),
        "word" => {
            let (suffix, word) = value.split_once(' ')?;
            (component(suffix) && word.bytes().all(in_word)).then_some(Rule::Word(suffix, word))
        }
        _ => None,
    }
}

fn in_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn has_word(text: &[u8], word: &str) -> bool {
    text.split(|&b| !in_word(b)).any(|w| w == word.as_bytes())
}

fn contains(text: &[u8], part: &str) -> bool {
    text.windows(part.len()).any(|w| w == part.as_bytes())
}

impl<'a> Policy<'a> {
    /// The policy these bytes state, or the first line that is wrong.
    pub(super) fn parse(bytes: &'a [u8]) -> Result<Self, usize> {
        if bytes.len() > MAX_BYTES {
            return Err(0);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| 0usize)?;
        let mut header = false;
        let mut limit = None;
        let mut count = 0;
        for line in text.split_terminator('\n') {
            count += 1;
            let Some(line) = content(line) else {
                continue;
            };
            let valid = if !header {
                header = true;
                line == HEADER
            } else if let Some(n) = line.strip_prefix("lines ") {
                let first = limit.is_none();
                limit = n
                    .bytes()
                    .all(|b| b.is_ascii_digit())
                    .then(|| n.parse::<u64>().ok())
                    .flatten()
                    .filter(|n| *n <= MAX_LIMIT);
                first && limit.is_some()
            } else {
                rule(line).is_some()
            };
            if !valid {
                return Err(count);
            }
        }
        // A file cut short must not read as a shorter policy.
        if !text.ends_with('\n') {
            return Err(count);
        }
        let limit = limit.ok_or(count)?;
        Ok(Self { limit, text })
    }

    fn rules(&self) -> impl Iterator<Item = Rule<'a>> {
        self.text
            .split_terminator('\n')
            .filter_map(content)
            .filter_map(rule)
    }

    /// Whether a change to this path always needs the owner.
    pub(super) fn protects(&self, path: &[u8]) -> bool {
        let top = path.split(|&b| b == b'/').next().unwrap_or_default();
        path == NAME.as_bytes()
            || !self
                .rules()
                .any(|r| matches!(r, Rule::Open(name) if name.as_bytes() == top))
            || self.reserves(path)
    }

    /// Whether a rule names this path as the owner's.
    fn reserves(&self, path: &[u8]) -> bool {
        self.rules().any(|r| match r {
            Rule::Path(p) => path
                .strip_prefix(p.as_bytes())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/")),
            Rule::Name(n) => path.split(|&b| b == b'/').any(|c| c == n.as_bytes()),
            Rule::Part(n) => path.split(|&b| b == b'/').any(|c| contains(c, n)),
            Rule::Open(_) | Rule::Text(_) | Rule::Word(..) => false,
        })
    }

    /// Whether adding or removing this line always needs the owner.
    pub(super) fn flags_line(&self, line: &str) -> bool {
        self.rules()
            .any(|r| matches!(r, Rule::Text(t) if line.contains(t)))
    }

    /// Whether changing a file with this content always needs the owner.
    pub(super) fn flags_file(&self, path: &[u8], data: &[u8]) -> bool {
        self.rules().any(|r| {
            matches!(r, Rule::Word(suffix, word)
                if path.ends_with(suffix.as_bytes()) && has_word(data, word))
        })
    }
}

/// What a commit's root holds under the policy's name.
pub(super) enum Found {
    File(Vec<u8>),
    Missing,
}

/// Read the policy at the root of the reader's tip. Anything but a
/// regular file there is no policy.
pub(super) fn read<A: Reservations>(reader: &mut Reader<'_, A>) -> Result<Found, Failure> {
    let mut id = None;
    reader.visit_tree(None, |entry| {
        if entry.name == NAME.as_bytes() && entry.mode == Mode::File {
            id = Some(entry.id);
        }
        Ok::<_, pack::Error>(())
    })?;
    Ok(match id {
        Some(id) => Found::File(reader.read_blob(id)?),
        None => Found::Missing,
    })
}

/// Whether a main lets anything land by itself.
pub(in crate::repository::integrate) enum State {
    Valid,
    Missing,
    /// The line that is wrong, 0 for the file as a whole.
    Malformed(usize),
}

pub(in crate::repository::integrate) fn state<A: Reservations>(
    main: &mut Reader<'_, A>,
) -> Result<State, Failure> {
    Ok(match read(main)? {
        Found::Missing => State::Missing,
        Found::File(data) => match Policy::parse(&data) {
            Ok(_) => State::Valid,
            Err(line) => State::Malformed(line),
        },
    })
}

/// `landing-policy REPO`: what protected main's policy says.
pub(super) fn show(
    admission: &impl Reservations,
    path: &Path,
    mut out: impl Write,
) -> Result<(), Failure> {
    let (objects, format, head) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let head = branch(admission, db, format, MAIN)?.ok_or(Failure::MissingBranch)?;
            Ok((objects, format, head))
        })
    })?;
    let mut buf = [0; 64];
    let spelling = schedule::hex(&mut buf, head.id)?;
    let tip = td_git::Tip::from_ref(format, spelling, MAIN).ok_or_else(invalid)?;
    let found = objects.inspect(admission, &head, tip, |reader| read(reader))?;
    match &found {
        Found::Missing => writeln!(out, "missing")?,
        Found::File(data) => match Policy::parse(data) {
            Ok(p) => writeln!(out, "valid {} {}", p.limit, p.rules().count())?,
            Err(line) => writeln!(out, "malformed {line}")?,
        },
    }
    Ok(out.flush()?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_grammar_is_a_policy() {
        let line = |text: &str| Policy::parse(text.as_bytes()).map(|p| p.limit);
        assert_eq!(line("# why\n\nauto-land 1\nlines 200\npath a/b\n"), Ok(200));
        assert_eq!(line("auto-land 1\nlines 0\n"), Ok(0));
        for (text, at) in [
            ("", 0),
            ("auto-land 1\n", 1),
            ("auto-land 2\nlines 5\n", 1),
            ("lines 5\nauto-land 1\n", 1),
            ("auto-land 1\nlines 5\nlines 5\n", 3),
            ("auto-land 1\nlines +5\n", 2),
            ("auto-land 1\nlines \n", 2),
            ("auto-land 1\nlines 10001\n", 2),
            ("auto-land 1\nlines 99999999999999999999\n", 2),
            ("auto-land 1\nlines 5\nallow x\n", 3),
            ("auto-land 1\nlines 5\npath\n", 3),
            ("auto-land 1\nlines 5\npath /a\n", 3),
            ("auto-land 1\nlines 5\npath a/\n", 3),
            ("auto-land 1\nlines 5\npath a/../b\n", 3),
            ("auto-land 1\nlines 5\npath a \n", 3),
            ("auto-land 1\nlines 5\npath  a\n", 3),
            ("auto-land 1\nlines 5\npath a\r\n", 3),
            ("auto-land 1\nlines 5\nname a/b\n", 3),
            ("auto-land 1\nlines 5\nopen a/b\n", 3),
            ("auto-land 1\nlines 5\nopen *\nopen\n", 4),
            ("auto-land 1\nlines 5\nword .rs\n", 3),
            ("auto-land 1\nlines 5\nword .rs a b\n", 3),
            (" auto-land 1\nlines 5\n", 1),
            // The last line may be cut short.
            ("auto-land 1\nlines 5\npath abc", 3),
        ] {
            assert_eq!(line(text), Err(at), "{text:?}");
        }
        assert!(Policy::parse(b"auto-land 1\nlines 5\n# \xff\n").is_err());
        let long = format!("auto-land 1\nlines 5\n#{}\n", "x".repeat(MAX_BYTES));
        assert!(Policy::parse(long.as_bytes()).is_err());
    }

    #[test]
    fn rules_match_whole_lines_and_words() {
        let p = Policy::parse(b"auto-land 1\nlines 5\ntext unsafe\nword .rs unsafe\n").unwrap();
        assert!(p.flags_line("    unsafe { x }\n"));
        assert!(p.flags_line("#![deny(unsafe_code)]\n"));
        assert!(!p.flags_line("safe\n"));
        assert!(p.flags_file(b"x.rs", b"fn a() {\n    unsafe{ x }\n}\n"));
        assert!(!p.flags_file(b"x.rs", b"#![forbid(unsafe_code)]\n"));
        assert!(!p.flags_file(b"x.md", b"unsafe\n"));
    }

    /// The cases the builder's own reading of the policy is held to too.
    #[test]
    fn shared_cases_hold() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let text = std::fs::read_to_string(root.join("tests/auto-land.cases")).unwrap();
        let (_, rest) = text.split_once("\nrules\n").unwrap();
        let (rules, cases) = rest.split_once("\nend\n").unwrap();
        let rules = format!("{rules}\n");
        let p = Policy::parse(rules.as_bytes()).unwrap();
        let mut seen = [0; 4];
        for line in cases.lines().filter(|l| !l.is_empty()) {
            let (kind, value) = line.split_once(' ').unwrap();
            let (at, holds) = match kind {
                "protected" => (0, p.protects(value.as_bytes())),
                "free" => (1, !p.protects(value.as_bytes())),
                "test" => {
                    let (name, module) = value.split_once(' ').unwrap();
                    let module = if module == "-" { "" } else { module };
                    (2, weigh::tested(name.as_bytes()) == Some(module.as_bytes()))
                }
                "source" => (3, weigh::tested(value.as_bytes()).is_none()),
                _ => (0, false),
            };
            assert!(holds, "{line}");
            *seen.get_mut(at).unwrap() += 1;
        }
        assert!(
            seen.iter()
                .zip([18, 12, 5, 9])
                .all(|(n, least)| *n >= least),
            "{seen:?}"
        );
    }

    /// td's own policy, read from the checkout. The builder's tests hold it
    /// against the tree, since they run for a change to any of it.
    fn repository() -> Vec<u8> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        std::fs::read(root.join(NAME)).unwrap()
    }

    /// Paths below a crate leave out its `td-`: affected-checks takes a
    /// crate's name for a read of it.
    fn td(path: &str) -> String {
        format!("td-{path}")
    }

    #[test]
    fn td_s_policy_covers_what_the_owner_reserved() {
        let data = repository();
        let p = Policy::parse(&data).unwrap();
        assert_eq!(p.limit, 200);
        for path in [
            "login/src/main.rs",
            "authd/src/main.rs",
            "secret/src/main.rs",
            "pass/src/main.rs",
            "fido/src/lib.rs",
            "luks/src/lib.rs",
            "install/ENCRYPTION.md",
            "install-plan/src/lib.rs",
            "primitives/src/lib.rs",
            "crypto/src/lib.rs",
            "tls-provider/src/lib.rs",
            "mta/src/http_auth.rs",
            "mta/src/device_credentials.rs",
            "mta/src/acme_command.rs",
            "mta/deploy/x",
            "mta/src/bin/td-mta-deploy/activation.rs",
            "compositor/src/attention.rs",
            "netd/src/wpa.rs",
            "netd/src/wifi.rs",
            "netd/src/sha1.rs",
            "postgres/src/scram.rs",
            "setup/src/recovery.rs",
            "init/src/getty.rs",
            "init/src/bootmenu.rs",
            "init/src/switchroot.rs",
            "busd/src/policy.rs",
            "busd/src/app_policy.rs",
            "agent/src/classifier.rs",
            "agent/src/confirm.rs",
            "agent/prompt/classifier-unconfined.txt",
            "agent/prompt/jev-request.txt",
            "cloud-fixture/src/lib.rs",
            "install-vm-test/src/lib.rs",
            "test-compositor/src/lib.rs",
            "txt/Cargo.toml",
            "txt/Cargo.lock",
            "txt/CLAUDE.local.md",
            "txt/AGENTS.override.md",
            "txt/GEMINI.md",
            "txt/DESIGN.md",
            "update/src/main.rs",
            "forge/forge.tdb",
            "forge/src/repository/integrate/land.rs",
            "forge/tests/client.rs",
            "forge/OPERATOR.md",
            // What the login and secret programs are made of.
            "json/src/lib.rs",
            "ui/src/widget.rs",
            "png/src/encode.rs",
            "mta/src/https.rs",
            "mta/src/postgres_devices.sql",
            "mta/src/config/listener.rs",
            "mail/src/config.rs",
            "agent/src/scan.rs",
            "agent/prompt/task.txt",
            "agent/src/bench.rs",
            "agent/src/calibrate.rs",
            "agent/src/workspace_oracle.rs",
            "mta/src/migration/deletions.rs",
            "mta/src/migration/inventory.rs",
            "mta/src/postgres_email_set/filing.rs",
            "mta/src/postgres_relay_worker.rs",
            "mta/src/replica_copy.rs",
            "mta/src/serve.rs",
            "mta/src/smtp_relay_ehlo.rs",
            // Typed passwords, cookies and what a site keeps.
            "page/src/controls.rs",
            "web/src/app.rs",
            "web/src/cookies/script.rs",
            "web/src/links.rs",
            "web/src/submit.rs",
            "js-web/src/fetch.js",
            "js-web/src/storage/durable.rs",
            "js-web/src/content/sites.rs",
            "js-web/src/history.rs",
            "web/src/realms.rs",
            "git/src/pack/index/replay.rs",
            "a-crate-nobody-classified/src/lib.rs",
        ] {
            assert!(p.protects(td(path).as_bytes()), "{path}");
        }
        for path in [
            // Unsafe code and dependencies.
            "UNSAFE.md",
            "unsafe/td-alloc.md",
            "recipes/src/source_pins.rs",
            // Trust documents and agent instructions.
            "TRUST.md",
            "SERVICES.md",
            "AGENTS.md",
            "CLAUDE.md",
            // The update path.
            "net/src/release/mod.rs",
            "publish",
            "www/upload",
            // The checks.
            "builder/src/ready.rs",
            "builder/src/affected.rs",
            "CHECKS.md",
            "DEVELOPMENT.md",
            "ci/revert-suspect.sh",
            "tests/start.sh",
            ".cargo/config.toml",
            "new-entry",
            NAME,
        ] {
            assert!(p.protects(path.as_bytes()), "{path}");
        }
        for path in [
            "txt/src/main.rs",
            "web/src/bookmarks.rs",
            "page/src/tree.rs",
            "mta/src/mailbox.rs",
            "png/src/lib.rs",
        ] {
            assert!(!p.protects(td(path).as_bytes()), "{path}");
        }
        for line in [
            "unsafe {",
            "    #[ignore]",
            "#[cfg_attr(miri, ignore)]",
            "    ignore = \"slow\"",
            "core::arch::global_asm!(",
        ] {
            assert!(p.flags_line(line), "{line}");
        }
        for held in [
            "unsafe {}",
            "use crate::key::Secret;",
            "Presented::parse(s)",
        ] {
            assert!(p.flags_file(b"x/src/sys.rs", held.as_bytes()), "{held}");
        }
    }
}
