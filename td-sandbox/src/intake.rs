//! td-sandbox's half of root's workspace launch intake (td-authd/DESIGN.md,
//! "Workspace launch intake"): one exact request line per connection, and
//! one answer, `ok` with what it found or did, or `refused` and why. A
//! launch's `ok` hands the connection on to the relay.

use crate::workload_accounts::KVM_REQUEST_PREFIX;
use crate::{refused, text};
#[cfg(test)]
use std::io::Read;
use std::io::{self, Write};

use std::path::Path;
#[cfg(test)]
use std::time::Duration;

pub use crate::workspace_intake::{lasting, shown, Answer, Intake, DELETED, EXISTS, LOG};
pub type Root<'a> = crate::workspace_intake::Root<
    'a,
    { MAX_REQUEST + KVM_REQUEST_PREFIX.len() + crate::sandbox_layout::MAX_BYTES + 16 },
>;
const MAX_REQUEST: usize = 8192;
#[cfg(test)]
use crate::workspace_intake::fields as parse;

/// `start NAME RUNTIME TERM`: td's shell on a PTY.
pub fn start(
    admission: &impl td_alloc::Reservations,
    name: &str,
    runtime: Option<&str>,
    term: &str,
    personal: bool,
) -> io::Result<String> {
    crate::workspace_intake::command_line(
        admission,
        &[
            if personal { "start-home" } else { "start" },
            name,
            runtime.unwrap_or("native"),
            term,
        ],
        &[],
        0,
        MAX_REQUEST,
        "the shell launch is too long for root's intake",
    )
}

/// `run NAME RUNTIME pty|pipes TERM WORD...`, each word `x` and its
/// argument's bytes in lowercase hex, so any argument is one word.
pub fn run(
    admission: &impl td_alloc::Reservations,
    name: &str,
    runtime: Option<&str>,
    terminal: bool,
    term: &str,
    command: &[String],
    personal: bool,
) -> io::Result<String> {
    crate::workspace_intake::command_line(
        admission,
        &[
            if personal { "run-home" } else { "run" },
            name,
            runtime.unwrap_or("native"),
            if terminal { "pty" } else { "pipes" },
            term,
        ],
        command,
        0,
        MAX_REQUEST,
        "the command is too long: root's intake takes 8192 bytes, each argument byte as two",
    )
}

pub fn launch_request(
    admission: &impl td_alloc::Reservations,
    line: String,
    layout: &crate::sandbox_layout::Layout,
    kvm: bool,
) -> io::Result<String> {
    let device = if kvm { KVM_REQUEST_PREFIX } else { "" };
    let count = layout.mounts().count();
    if count == 0 && !kvm {
        return Ok(line);
    }
    let mut request = String::new();
    let header = count
        .checked_ilog10()
        .map_or(0, |power| "mounts \n".len() + power as usize + 1);
    let bytes = header
        .saturating_add(layout.encoded_len(""))
        .saturating_add(device.len())
        .saturating_add(line.len());
    td_alloc::reserve_string_in(admission, &mut request, bytes).map_err(refused)?;
    if count != 0 {
        td_alloc::write_fmt_in(admission, &mut request, format_args!("mounts {count}\n"))
            .map_err(refused)?;
        layout.encode_into(admission, "", &mut request)?;
    }
    for part in [device, &line] {
        td_alloc::push_str_in(admission, &mut request, part).map_err(refused)?;
    }
    Ok(request)
}

/// `create NAME`, `delete NAME` or `status NAME`.
pub fn simple(verb: &str, name: &str) -> io::Result<String> {
    text(format_args!("{verb} {name}\n"))
}

/// `grant NAME ro|rw PATH`, PATH relative to the human's home.
pub fn grant(
    admission: &impl td_alloc::Reservations,
    name: &str,
    write: bool,
    path: &str,
) -> io::Result<String> {
    td_alloc::format_in(
        admission,
        format_args!("grant {name} {} {path}\n", if write { "rw" } else { "ro" }),
    )
    .map_err(refused)
}

/// `revoke NAME PATH`.
pub fn revoke(
    admission: &impl td_alloc::Reservations,
    name: &str,
    path: &str,
) -> io::Result<String> {
    td_alloc::format_in(admission, format_args!("revoke {name} {path}\n")).map_err(refused)
}

/// `network NAME off|host`.
pub fn network(
    admission: &impl td_alloc::Reservations,
    name: &str,
    host: bool,
) -> io::Result<String> {
    td_alloc::format_in(
        admission,
        format_args!("network {name} {}\n", if host { "host" } else { "off" }),
    )
    .map_err(refused)
}

/// A created sandbox's account uid, from `ok UID`.
pub fn created(rest: &str) -> io::Result<u32> {
    rest.strip_suffix('\n')
        .and_then(decimal)
        .ok_or_else(|| io::Error::other("root's workspace intake answered amiss"))
}

/// The uid `text` spells in canonical decimal, as root writes it.
fn decimal(text: &str) -> Option<u32> {
    crate::workload_accounts::canonical_decimal(text)
        .then(|| text.parse::<u32>().ok())
        .flatten()
}

/// What root holds of a sandbox, as `status` answers it.
#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    /// No account: the ledger holds no sandbox of the name.
    Absent,
    /// An account holding no file and no grant row, a deleted sandbox's
    /// among them: creating it loses nothing.
    Free(u32),
    /// An account holding files or grant rows: a creation is refused, and
    /// a record of it is made by adopting it.
    Held(u32),
}

/// `absent`, `free UID` or `held UID`.
pub fn status(rest: &str) -> io::Result<Status> {
    let amiss = || io::Error::other("root's workspace intake answered amiss");
    let line = rest.strip_suffix('\n').ok_or_else(amiss)?;
    if line == "absent" {
        return Ok(Status::Absent);
    }
    let (state, uid) = line.split_once(' ').ok_or_else(amiss)?;
    let uid = decimal(uid).ok_or_else(amiss)?;
    match state {
        "free" => Ok(Status::Free(uid)),
        "held" => Ok(Status::Held(uid)),
        _ => Err(amiss()),
    }
}

/// Borrow validated grant rows from the caller's reusable reply.
pub fn query_grants<'a>(
    admission: &impl td_alloc::Reservations,
    root: &Root<'_>,
    name: &str,
    reply: &'a mut Vec<u8>,
) -> io::Result<GrantRows<'a>> {
    grant_rows(accepted(
        admission,
        query_name(admission, root, "grants", name, reply)?,
    )?)
}

/// Named create, status and grants queries all fit the same six-byte verb slot.
pub fn query_name<'a>(
    admission: &impl td_alloc::Reservations,
    intake: &impl Intake,
    verb: &str,
    name: &str,
    reply: &'a mut Vec<u8>,
) -> io::Result<Answer<&'a str>> {
    let mut buffer = [0; "grants \n".len() + crate::workload_accounts::MAX_NAME_BYTES];
    let mut line = io::Cursor::new(buffer.as_mut_slice());
    writeln!(line, "{verb} {name}")?;
    let len = line.position() as usize;
    let bytes = buffer.get(..len).ok_or(io::ErrorKind::InvalidData)?;
    intake.ask_into(
        admission,
        std::str::from_utf8(bytes).map_err(io::Error::other)?,
        reply,
    )
}

pub fn accepted<'a>(
    admission: &impl td_alloc::Reservations,
    answer: Answer<&'a str>,
) -> io::Result<&'a str> {
    match answer {
        Answer::Ok(rest) => Ok(rest),
        Answer::Refused(reason) => Err(td_alloc::string_in(admission, shown(reason))
            .map_or_else(|_| io::ErrorKind::Other.into(), io::Error::other)),
    }
}

pub struct GrantRows<'a> {
    pub uid: u32,
    pub host: bool,
    rows: &'a str,
    count: usize,
}

fn grant_row(row: &str) -> Option<(&str, bool)> {
    let (access, path) = row.split_once('\t')?;
    match access {
        "rw" => Some((path, true)),
        "ro" => Some((path, false)),
        _ => None,
    }
}

/// `ok UID NETWORK COUNT` and COUNT `ACCESS<TAB>PATH` lines.
pub fn grant_rows(rest: &str) -> io::Result<GrantRows<'_>> {
    let amiss = || io::Error::other("root's workspace intake answered amiss");
    let (head, rows) = rest.split_once('\n').ok_or_else(amiss)?;
    let mut words = head.split(' ');
    let (Some(uid), Some(network), Some(count), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return Err(amiss());
    };
    let uid = uid.parse::<u32>().map_err(|_| amiss())?;
    let host = match network {
        "host" => true,
        "off" => false,
        _ => return Err(amiss()),
    };
    let count = count.parse::<usize>().map_err(|_| amiss())?;
    let mut actual = 0;
    for row in rows.split_terminator('\n') {
        grant_row(row).ok_or_else(amiss)?;
        actual += 1;
    }
    if !(rows.is_empty() || rows.ends_with('\n')) || actual != count {
        return Err(amiss());
    }
    Ok(GrantRows {
        uid,
        host,
        rows,
        count,
    })
}

impl GrantRows<'_> {
    pub fn iter(&self) -> impl Iterator<Item = (&str, bool)> {
        // Construction checked every row with this parser.
        self.rows.split_terminator('\n').filter_map(grant_row)
    }

    pub fn directories<T>(
        &self,
        admission: &impl td_alloc::Reservations,
        mut resolve: impl FnMut(&str) -> io::Result<T>,
    ) -> io::Result<Vec<(T, bool)>> {
        let mut directories = Vec::new();
        td_alloc::reserve_vec_exact(admission, &mut directories, self.count).map_err(refused)?;
        for (path, write) in self.iter() {
            td_alloc::push_in(admission, &mut directories, (resolve(path)?, write))
                .map_err(refused)?;
        }
        Ok(directories)
    }
}

/// `path`, an absolute directory of the human's, relative to the human's
/// `home` as both are canonical: the form a grant row holds. The home
/// itself and anything outside it have none.
pub fn relative<'a>(home: &Path, path: &'a Path) -> Option<&'a str> {
    let relative = path.strip_prefix(home).ok()?;
    relative.to_str().filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

    /// Each request is the exact line td-authd's intake parses (its own
    /// tests hold the same lines).
    #[test]
    fn requests_are_the_lines_the_intake_parses() -> io::Result<()> {
        assert_eq!(
            start(&UNLIMITED, "default", None, "xterm-256color", false)?,
            "start default native xterm-256color\n"
        );
        assert_eq!(
            start(
                &UNLIMITED,
                "tools",
                Some("freedesktop-sdk-25-08"),
                "linux",
                true
            )?,
            "start-home tools freedesktop-sdk-25-08 linux\n"
        );
        assert_eq!(
            run(
                &UNLIMITED,
                "oracle",
                None,
                false,
                "dumb",
                &[
                    "/bin/sh".into(),
                    "-c".into(),
                    "echo 'a b'\nexit 3".into(),
                    String::new()
                ],
                false
            )?,
            "run oracle native pipes dumb x2f62696e2f7368 x2d63 x6563686f202761206227\
             0a657869742033 x\n"
        );
        assert_eq!(
            run(
                &UNLIMITED,
                "tools",
                Some("freedesktop-sdk-25-08"),
                true,
                "xterm",
                &["ls".into()],
                true
            )?,
            "run-home tools freedesktop-sdk-25-08 pty xterm x6c73\n"
        );
        assert!(run(
            &UNLIMITED,
            "x",
            None,
            false,
            "dumb",
            &["a".repeat(MAX_REQUEST)],
            false
        )
        .is_err());
        assert_eq!(simple("create", "default")?, "create default\n");
        assert_eq!(simple("delete", "default")?, "delete default\n");
        assert_eq!(
            grant(&UNLIMITED, "default", true, "src/my project")?,
            "grant default rw src/my project\n"
        );
        assert_eq!(
            grant(&UNLIMITED, "default", false, "src")?,
            "grant default ro src\n"
        );
        assert_eq!(
            revoke(&UNLIMITED, "default", "src")?,
            "revoke default src\n"
        );
        assert_eq!(
            network(&UNLIMITED, "default", true)?,
            "network default host\n"
        );
        assert_eq!(
            network(&UNLIMITED, "default", false)?,
            "network default off\n"
        );
        Ok(())
    }

    #[test]
    fn bounded_launch_uses_the_callers_allowance() -> io::Result<()> {
        let args = ["λ x\n".into(), String::new()];
        let mut layout = crate::sandbox_layout::Layout::default();
        layout.row("src\t/work")?;
        let encode = |a: &td_alloc::Alloc| run(a, "tools", None, false, "dumb", &args, false);
        td_alloc::with_reservation_limit(0, || -> io::Result<()> {
            let zero = td_alloc::Alloc::new(0);
            assert_eq!(
                encode(&zero).err().map(|e| e.kind()),
                Some(io::ErrorKind::OutOfMemory)
            );
            let line = encode(&td_alloc::Alloc::new(1))?;
            let original = line.as_ptr();
            let plain = launch_request(&zero, line, &Default::default(), false)?;
            assert_eq!(plain.as_ptr(), original);
            let expected = "mounts 1\nsrc\t/work\nkvm run tools native pipes dumb xcebb20780a x\n";
            let one = td_alloc::Alloc::new(1);
            assert_eq!(
                encode(&one)
                    .and_then(|line| launch_request(&one, line, &layout, true))
                    .err()
                    .map(|e| e.kind()),
                Some(io::ErrorKind::OutOfMemory)
            );
            let two = td_alloc::Alloc::new(2);
            assert_eq!(
                launch_request(&two, encode(&two)?, &layout, true)?,
                expected
            );
            let mut prior = String::from("prefix");
            assert!(layout.encode_into(&zero, "mount=", &mut prior).is_err());
            assert_eq!(prior, "prefix");
            assert!(start(&zero, "tools", None, "dumb", false).is_err());
            assert_eq!(
                start(&td_alloc::Alloc::new(1), "tools", None, "dumb", false)?,
                "start tools native dumb\n"
            );
            let limit = "x".repeat(MAX_REQUEST + 1 - "start tools native \n".len());
            let error = start(&zero, "tools", None, &limit, false)
                .err()
                .ok_or_else(|| io::Error::other("accepted oversized shell line"))?;
            assert!(error.to_string().contains("too long"));
            Ok(())
        })
    }

    #[test]
    fn line_limit_counts_header_spaces_empty_words_and_newline() -> io::Result<()> {
        let prefix = run(
            &UNLIMITED,
            "x",
            None,
            false,
            "dumb",
            &[String::new()],
            false,
        )?;
        let word = "a".repeat((MAX_REQUEST - prefix.len()) / 2);
        let fill = if (MAX_REQUEST - prefix.len()) % 2 == 1 {
            "xx"
        } else {
            "x"
        };
        let args = [word];
        assert_eq!(
            run(
                &td_alloc::Alloc::new(1),
                fill,
                None,
                false,
                "dumb",
                &args,
                false
            )?
            .len(),
            MAX_REQUEST
        );
        let over = format!("{fill}x");
        let error = run(
            &td_alloc::Alloc::new(0),
            &over,
            None,
            false,
            "dumb",
            &args,
            false,
        )
        .err()
        .ok_or_else(|| io::Error::other("accepted oversized request"))?;
        assert!(error.to_string().contains("too long"));
        Ok(())
    }

    #[test]
    fn kvm_launch_request_preserves_the_mount_prelude() -> io::Result<()> {
        let line = "start tools native linux\n";
        let mut layout = crate::sandbox_layout::Layout::default();
        assert_eq!(
            launch_request(&UNLIMITED, line.into(), &layout, false)?,
            line
        );
        assert_eq!(
            launch_request(&UNLIMITED, line.into(), &layout, true)?,
            format!("kvm {line}")
        );
        layout.row("src\t/work")?;
        assert_eq!(
            launch_request(&UNLIMITED, line.into(), &layout, true)?,
            format!("mounts 1\nsrc\t/work\nkvm {line}")
        );
        Ok(())
    }

    #[test]
    fn answers_are_ok_or_a_refusal_and_nothing_else() -> io::Result<()> {
        assert_eq!(parse(b"ok\n")?, Answer::Ok(""));
        assert_eq!(parse(b"ok 98304\n")?, Answer::Ok("98304\n"));
        assert_eq!(
            parse(b"refused sandbox x has no account\n")?,
            Answer::Refused("sandbox x has no account")
        );
        for amiss in [
            &b""[..],
            b"ok",
            b"ok98304\n",
            b"okay\n",
            b"refused \n",
            b"refused a\nb\n",
            b"refused a",
            b"no\n",
            b"ok \xff\n",
        ] {
            assert!(parse(amiss).is_err(), "{amiss:?}");
        }
        assert_eq!(created("98304\n")?, 98304);
        assert_eq!(status("absent\n")?, Status::Absent);
        assert_eq!(status("free 98304\n")?, Status::Free(98304));
        assert_eq!(status("held 98305\n")?, Status::Held(98305));
        for amiss in ["absent", "held\n", "held x\n", "gone 1\n", "free 01\n"] {
            assert!(status(amiss).is_err(), "{amiss:?}");
        }
        for amiss in ["98304", "098304\n", "x\n", "\n"] {
            assert!(created(amiss).is_err(), "{amiss:?}");
        }
        let rows = grant_rows("98304 host 2\nro\tMy Pictures\nrw\tsrc/td\n")?;
        assert_eq!((rows.uid, rows.host), (98304, true));
        assert!(rows.iter().eq([("My Pictures", false), ("src/td", true)]));
        let rows = grant_rows("98305 off 0\n")?;
        assert_eq!((rows.uid, rows.host), (98305, false));
        assert_eq!(rows.iter().next(), None);
        assert_eq!(
            grant_rows("98304 host 2\nro\ta\nrx\tb\n")
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::Other)
        );
        for amiss in [
            "98304 host 1\n",
            "98304 host 18446744073709551615\nro\ta\n",
            "98304 host 1\nrx\ta\n",
            "98304 on 0\n",
            "98304 host\n",
            "98304 off 1\nro\ta",
            "x off 0\n",
        ] {
            assert!(grant_rows(amiss).is_err(), "{amiss:?}");
        }
        Ok(())
    }

    /// A grant's path is relative to the canonical home, below it; the
    /// home itself and anything beside it have no grant form.
    #[test]
    fn only_a_directory_below_the_home_has_a_grant_form() {
        let home = Path::new("/var/home/tester");
        assert_eq!(
            relative(home, Path::new("/var/home/tester/sandbox")),
            Some("sandbox")
        );
        assert_eq!(
            relative(home, Path::new("/var/home/tester/src/my project")),
            Some("src/my project")
        );
        for outside in [
            "/var/home/tester",
            "/var/home/testers/x",
            "/home/tester/x",
            "/srv/data",
            "/",
        ] {
            assert_eq!(relative(home, Path::new(outside)), None, "{outside}");
        }
    }

    /// A launch whose connection ends before its answer, or whose answer
    /// refuses, never reaches the relay; `ok` hands the connection on.
    #[test]
    fn a_launch_takes_only_its_answer_line() -> io::Result<()> {
        let dir = td_fs::TempDir::new("sandbox-intake")?;
        let socket = dir.join("workspace");
        let listener = std::os::unix::net::UnixListener::bind(&socket)?;
        let root = Root {
            socket: &socket,
            patience: Duration::ZERO,
        };
        let server = std::thread::spawn(move || -> io::Result<Vec<Vec<u8>>> {
            let mut seen = Vec::new();
            for answer in [&b"ok\n\x04"[..], b"refused no such sandbox\n", b""] {
                let (mut stream, _) = listener.accept()?;
                let mut line = Vec::new();
                let mut byte = [0u8; 1];
                while line.last() != Some(&b'\n') {
                    stream.read_exact(&mut byte)?;
                    let [read] = byte;
                    line.push(read);
                }
                seen.push(line);
                stream.write_all(answer)?;
            }
            Ok(seen)
        });
        let mut relay = td_alloc::with_reservation_limit(0, || {
            root.launch(&td_alloc::Alloc::new(0), "start default native xterm\n")
        })?;
        let mut first = [0u8; 1];
        relay.read_exact(&mut first)?;
        assert_eq!(first, [4]);
        let refused = root
            .launch(&UNLIMITED, "start default native xterm\n")
            .err();
        assert_eq!(
            refused.map(|e| e.to_string()).as_deref(),
            Some("no such sandbox")
        );
        let closed = root
            .launch(&UNLIMITED, "start default native xterm\n")
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(closed.contains(LOG), "{closed}");
        let seen = server
            .join()
            .map_err(|_| io::Error::other("server panicked"))??;
        assert_eq!(seen.len(), 3);
        // No intake at all names what is missing.
        let missing = Root {
            socket: &dir.join("absent"),
            patience: Duration::ZERO,
        };
        let error = missing.ask("create x\n").err().map(|e| e.to_string());
        assert!(error.unwrap_or_default().contains("workspace-intake"));
        Ok(())
    }
}
