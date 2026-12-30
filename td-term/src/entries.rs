//! A person's own launcher entries (td-term/DESIGN.md, "Own launcher
//! entries"): what a line of `~/.config/td-launcher` means, and how td-term,
//! as the person, starts what it names.

use crate::entry_names::{self, LISTING_BYTES, NAME_BYTES, WHOLE_FILE};
use crate::entry_web::{self, Desktop};
use crate::session::{self, Account};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use td_alloc::{Alloc, Reservations};
use td_pty::ChildCommand;
use td_ui::open::{web_link, NotWeb, MAX_WEB_LINK};

pub static UNLIMITED: Alloc = Alloc::UNLIMITED;

const FILE: &str = ".config/td-launcher";
/// Far above any file a person writes; it bounds what a listing reads.
const FILE_BYTES: u64 = 1024 * 1024;
const TD_TERM: &str = "/bin/td-term";
pub const HOLD: &str = "hold";
/// Before a command's words, so that none of them is taken for `SAY`.
const COMMAND_NEXT: &str = "--";
const SAY: &str = "--say";
pub const NAMES: &str = "--names";
pub const WAIT: &str = "--wait";
/// Ctrl-C: the person ended it.
const INTERRUPTED: i32 = 130;
const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
/// What a terminal's child is told about its terminal.
const TERMINAL_ONLY: &[&str] = &["COLORTERM", "TERM", "TERMINFO"];

const KIND: &str = "it does not start with `terminal`, `window` or `web`";
const EQUALS: &str = "it has no `=` between the name and the command";
const NAME: &str =
    "a name is 1 to 64 plain letters, digits, signs and spaces, and does not start with `-`";
const COMMAND: &str = "it has no command after the `=`";
const LINK: &str = "after the `=` goes one http:// or https:// link, with no space in it";
const LONG: &str = "its link is longer than the 8192 bytes the desktop opens";
const CONTROL: &str = "it holds a control character";
const TEXT: &str = "it is not UTF-8 text";
const OPEN: &str = "a quotation mark is not closed";
const BACKSLASH: &str = "it ends in a backslash";
const SHELL: &str = "no shell runs it: put ' ' around | & ; < > ( ) $ ` * ? [ # ~ \
                     or write sh -c '...'";
const TWICE: &str = "a line above it has this name";
const ROOM: &str = "the launcher has no room for more names than the lines above it hold";
pub const MEMORY: &str = "there is no memory for it";

const EXAMPLE: &str = "\
Write one line for each entry, for example:

    terminal  Box 2 Codex = td-mux connect box2 codex
    window    My notes    = td-editor ~/notes.md
    web       Forge       = https://code.tdlinux.org/
";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Terminal,
    Window,
    Web,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Window => "window",
            Self::Web => "web",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Entry<'a> {
    kind: Kind,
    name: &'a str,
    command: &'a str,
}

/// The good lines in their order, and each wrong one's number and why.
#[derive(Default)]
struct Entries<'a> {
    good: Vec<Entry<'a>>,
    wrong: Vec<(u32, &'static str)>,
}

/// One line's entry, or nothing for an empty one and a comment.
fn entry(line: &str) -> Result<Option<Entry<'_>>, &'static str> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    if line.chars().any(|c| c.is_control() && c != '\t') {
        return Err(CONTROL);
    }
    let (kind, rest) = line.split_once([' ', '\t']).ok_or(KIND)?;
    let kind = [Kind::Terminal, Kind::Window, Kind::Web]
        .into_iter()
        .find(|known| known.word() == kind)
        .ok_or(KIND)?;
    let (name, command) = rest.split_once('=').ok_or(EQUALS)?;
    let name = name.trim();
    if !entry_names::valid(name) {
        return Err(NAME);
    }
    Ok(Some(Entry {
        kind,
        name,
        command: command.trim(),
    }))
}

/// The words of a command, quoted as on a command line. What a shell would
/// act on and no quotes cover is refused, since nothing here would.
fn words(
    admission: &impl Reservations,
    command: &str,
    home: &str,
) -> Result<Vec<String>, &'static str> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        if matches!(c, ' ' | '\t') {
            if let Some(word) = word.take() {
                td_alloc::push_in(admission, &mut words, word).map_err(|_| MEMORY)?;
            }
            continue;
        }
        let first = word.is_none();
        let word = word.get_or_insert_default();
        let mut push = |c: char| {
            td_alloc::push_str_in(admission, word, c.encode_utf8(&mut [0; 4])).map_err(|_| MEMORY)
        };
        match c {
            '\'' => loop {
                match chars.next().ok_or(OPEN)? {
                    '\'' => break,
                    c => push(c)?,
                }
            },
            '"' => loop {
                match chars.next().ok_or(OPEN)? {
                    '"' => break,
                    '$' | '`' => return Err(SHELL),
                    '\\' => match chars.next().ok_or(OPEN)? {
                        c @ ('"' | '\\' | '$' | '`') => push(c)?,
                        c => {
                            push('\\')?;
                            push(c)?;
                        }
                    },
                    c => push(c)?,
                }
            },
            '\\' => push(chars.next().ok_or(BACKSLASH)?)?,
            '~' if first && matches!(chars.peek(), None | Some('/' | ' ' | '\t')) => {
                td_alloc::push_str_in(admission, word, home).map_err(|_| MEMORY)?;
            }
            '|' | '&' | ';' | '<' | '>' | '(' | ')' | '$' | '`' | '*' | '?' | '[' => {
                return Err(SHELL)
            }
            '#' | '~' if first => return Err(SHELL),
            c => push(c)?,
        }
    }
    if let Some(word) = word {
        td_alloc::push_in(admission, &mut words, word).map_err(|_| MEMORY)?;
    }
    if words.first().is_none_or(String::is_empty) {
        return Err(COMMAND);
    }
    Ok(words)
}

/// What an entry runs: its command's words, or its one link as written.
fn runs(
    admission: &impl Reservations,
    entry: &Entry,
    home: &str,
) -> Result<Vec<String>, &'static str> {
    if entry.kind != Kind::Web {
        return words(admission, entry.command, home);
    }
    web_link(entry.command).map_err(|why| match why {
        NotWeb::Long => LONG,
        NotWeb::Scheme | NotWeb::Form => LINK,
    })?;
    let mut runs = Vec::new();
    let link = td_alloc::string_in(admission, entry.command).map_err(|_| MEMORY)?;
    td_alloc::push_in(admission, &mut runs, link).map_err(|_| MEMORY)?;
    Ok(runs)
}

fn entries<'a>(
    admission: &impl Reservations,
    file: &'a [u8],
    home: &str,
) -> Result<Entries<'a>, &'static str> {
    let mut found = Entries::default();
    let mut room = LISTING_BYTES.checked_sub(entry_names::listing_bytes([].into_iter()));
    for (number, line) in (1..).zip(file.split(|byte| *byte == b'\n')) {
        let read = std::str::from_utf8(line)
            .map_err(|_| TEXT)
            .and_then(entry)
            .and_then(|entry| {
                let Some(entry) = entry else { return Ok(None) };
                runs(admission, &entry, home)?;
                let same = |known: &Entry| known.name.eq_ignore_ascii_case(entry.name);
                if found.good.iter().any(same) {
                    return Err(TWICE);
                }
                let needs = entry.name.len().saturating_add(1);
                // Past the first name that does not fit, not a shorter one either.
                room = room.and_then(|room| room.checked_sub(needs));
                room.ok_or(ROOM)?;
                Ok(Some(entry))
            });
        match read {
            Ok(None) => {}
            Ok(Some(entry)) => {
                td_alloc::push_in(admission, &mut found.good, entry).map_err(|_| MEMORY)?;
            }
            Err(why) => {
                td_alloc::push_in(admission, &mut found.wrong, (number, why))
                    .map_err(|_| MEMORY)?;
            }
        }
    }
    Ok(found)
}

/// The file's bytes; without a file, none.
fn read(home: &str) -> io::Result<Option<Vec<u8>>> {
    let missing = |error: io::Error| match error.kind() {
        io::ErrorKind::NotFound => Ok(None),
        _ => Err(error),
    };
    // A link there is the person's own, to where they keep such files.
    let written = said(format_args!("{home}/{FILE}"));
    let path = match std::fs::canonicalize(&written) {
        Ok(path) => path,
        Err(_) if std::fs::read_link(&written).is_ok() => {
            return Err(io::Error::other("it is a link to nothing"))
        }
        Err(error) => return missing(error),
    };
    td_fs::read_bounded_real_file(&path, "the file", FILE_BYTES)
        .map_or_else(missing, |b| Ok(Some(b)))
}

/// `td-term entries`: what the file says and what is wrong in it, for the
/// person. The status is 1 if anything is.
pub fn show(account: &Account) -> Result<u8, String> {
    let write = |error: io::Error| said(format_args!("write the entries: {error}"));
    let mut out = io::stdout().lock();
    let file = match read(&account.home) {
        Ok(Some(file)) => file,
        Ok(None) => {
            writeln!(out, "There is no ~/{FILE}. {EXAMPLE}").map_err(write)?;
            return Ok(0);
        }
        Err(error) => return Err(unreadable(&error)),
    };
    let found = entries(&UNLIMITED, &file, &account.home)?;
    for entry in &found.good {
        writeln!(
            out,
            "{:<8}  {} = {}",
            entry.kind.word(),
            entry.name,
            entry.command
        )
        .map_err(write)?;
    }
    for (number, why) in &found.wrong {
        writeln!(out, "Line {number} of ~/{FILE} is wrong: {why}.").map_err(write)?;
    }
    Ok(u8::from(!found.wrong.is_empty()))
}

/// `td-term entries --wait`: `show`, for a window that would close with it.
pub fn show_and_wait(account: &Account) -> Result<u8, String> {
    if let Err(why) = show(account) {
        let _ = writeln!(io::stdout(), "{why}");
    }
    let _ = write!(io::stdout(), "Press Enter to close this window. ");
    let _ = io::stdout().flush();
    td_pty::await_enter(&mut io::stdin());
    Ok(0)
}

/// `td-term entries --names`: the listing for root and the launcher's card.
pub fn list(account: &Account) -> Result<u8, String> {
    write_names(account, &mut io::stdout()).map(|()| 0)
}

fn write_names(account: &Account, out: &mut impl Write) -> Result<(), String> {
    let mut storage = [0; LISTING_BYTES];
    let file = read(&account.home);
    let found = match &file {
        Ok(Some(file)) => entries(&UNLIMITED, file, &account.home)?,
        Ok(None) => Entries::default(),
        Err(_) => Entries {
            wrong: td_alloc::copy_vec(&UNLIMITED, &[(WHOLE_FILE, TEXT)]).map_err(|_| MEMORY)?,
            ..Entries::default()
        },
    };
    let wrong = found.wrong.first().map_or(0, |(number, _)| *number);
    let names = found.good.iter().map(|entry| entry.name);
    let bytes = entry_names::write(&mut storage, wrong, names).ok_or(ROOM)?;
    out.write_all(bytes)
        .and_then(|()| out.flush())
        .map_err(|error| said(format_args!("write the names: {error}")))
}

fn unreadable(error: &io::Error) -> String {
    said(format_args!("~/{FILE} cannot be read: {error}"))
}

pub fn said(text: std::fmt::Arguments<'_>) -> String {
    td_alloc::format_in(&UNLIMITED, text).unwrap_or_default()
}

/// What `name` starts by the file as it is now, or why it starts nothing.
fn find(home: &str, name: &str) -> Result<(Kind, Vec<String>), String> {
    let file = read(home)
        .map_err(|error| unreadable(&error))?
        .unwrap_or_default();
    let found = entries(&UNLIMITED, &file, home)?;
    if let Some(entry) = found.good.iter().find(|entry| entry.name == name) {
        return Ok((entry.kind, runs(&UNLIMITED, entry, home)?));
    }
    Err(match found.wrong.first() {
        None => said(format_args!("~/{FILE} no longer has this entry.")),
        Some((number, why)) => said(format_args!(
            "~/{FILE} no longer has this entry. Line {number} there is wrong: {why}."
        )),
    })
}

/// The system's programs, then the person's own: td-term's shell has the
/// first alone, a server login both.
fn search_path(home: &str) -> String {
    if home.contains(':') {
        return said(format_args!("/bin"));
    }
    said(format_args!("/bin:{home}/.local/bin"))
}

/// Starts entry `name` and answers what this terminal then runs: a
/// `terminal` entry's command, or the reason why a `window` program or a `web`
/// page did not start or failed. One that went well leaves nothing to say.
pub fn start(
    account: &Account,
    name: &str,
    display: &Path,
) -> Result<Option<Vec<OsString>>, String> {
    start_on(&Desktop::here(), account, name, display)
}

fn start_on(
    desktop: &Desktop,
    account: &Account,
    name: &str,
    display: &Path,
) -> Result<Option<Vec<OsString>>, String> {
    let mut held = Vec::new();
    let mut push = |word| td_alloc::push_in(&UNLIMITED, &mut held, word).map_err(|_| MEMORY);
    push(TD_TERM.into())?;
    push(HOLD.into())?;
    let why = match find(&account.home, name) {
        Ok((Kind::Terminal, words)) => {
            push(COMMAND_NEXT.into())?;
            for word in words {
                push(word.into())?;
            }
            return Ok(Some(held));
        }
        Ok((Kind::Window, words)) => match window(account, &words, display)?.status() {
            Ok(status) if status.success() || status.signal().is_some_and(asked) => {
                return Ok(None)
            }
            Ok(status) => said(format_args!(
                "it ended with {status}. To read what it says, start its command from \
                     a terminal."
            )),
            Err(error) => {
                let program = words.first().map_or("", String::as_str);
                said(format_args!("{program} could not be started: {error}"))
            }
        },
        Ok((Kind::Web, words)) => {
            let link = words.first().ok_or(LINK)?;
            let bus = entry_web::bus(account.uid);
            let program = |name: &str| {
                let mut command = program(account, name, display)?;
                command.env("DBUS_SESSION_BUS_ADDRESS", &bus);
                Ok(command)
            };
            match entry_web::open(desktop, link, program) {
                Ok(()) => return Ok(None),
                Err(why) => why,
            }
        }
        Err(why) => why,
    };
    push(SAY.into())?;
    push(said(format_args!("{name}: {why}")).into())?;
    Ok(Some(held))
}

/// The signals that ask a program to end: a logout's and `kill`'s.
fn asked(signal: i32) -> bool {
    matches!(signal, SIGHUP | SIGINT | SIGTERM)
}

fn window(account: &Account, words: &[String], display: &Path) -> Result<Command, String> {
    let (name, arguments) = words.split_first().ok_or(COMMAND)?;
    let mut command = program(account, name, display)?;
    command.args(arguments);
    Ok(command)
}

/// A program, with what one typed in a terminal window has around it but the
/// terminal.
fn program(account: &Account, name: &str, display: &Path) -> Result<Command, String> {
    let display = display.to_str().ok_or("the display's path is not UTF-8")?;
    let control = std::env::var("TD_CONTROL_SOCKET").ok();
    let environment = session::environment(account, control.as_deref(), display);
    let mut command = Command::new(name);
    command
        .stdin(Stdio::null())
        .current_dir(&account.home)
        .env_clear()
        .envs(
            environment
                .into_iter()
                .filter(|(name, _)| !TERMINAL_ONLY.contains(&name.as_str())),
        )
        .env("PATH", search_path(&account.home));
    Ok(command)
}

/// `td-term hold -- PROGRAM [ARG...]`, a terminal's `--command`: the program
/// leads a session on this terminal, so ssh can ask and Ctrl-C reaches it
/// alone, and a failure's last words stay until Enter. Always 0: whoever
/// could be told has read it here.
pub fn hold(words: Vec<OsString>) -> Result<u8, String> {
    let terminal = io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map(File::from)
        .map_err(|error| said(format_args!("duplicate the terminal: {error}")))?;
    let mut environment = Vec::new();
    let mut set = |name, value| {
        td_alloc::push_in(&UNLIMITED, &mut environment, (name, value)).map_err(|_| MEMORY)
    };
    let home = std::env::var("HOME").ok().filter(|h| h.starts_with('/'));
    for (name, value) in std::env::vars_os() {
        let path = home.as_deref().filter(|_| name == "PATH").map(search_path);
        set(name, path.map_or(value, OsString::from))?;
    }
    held(terminal, words, &environment)?;
    Ok(0)
}

fn held(
    mut terminal: File,
    mut words: Vec<OsString>,
    environment: &[(OsString, OsString)],
) -> Result<(), String> {
    if words.len() < 2 {
        return Err(COMMAND.into());
    }
    let mut first = words.drain(..2);
    let (how, what) = (first.next(), first.next().unwrap_or_default());
    drop(first);
    // A write fails only once the window is gone, and then the read ends too.
    let _ = if how.is_some_and(|how| how == SAY) {
        writeln!(terminal, "{}", what.to_str().unwrap_or_default())
    } else {
        let command = ChildCommand {
            program: what.into(),
            arguments: words,
            leads_session: true,
        };
        let slave = terminal
            .try_clone()
            .map_err(|error| said(format_args!("duplicate the terminal: {error}")))?;
        let ended =
            td_pty::spawn(&command, environment, Path::new("."), slave).and_then(|mut child| {
                child
                    .wait()
                    .map_err(|error| said(format_args!("wait for it: {error}")))
            });
        match ended {
            Ok(status)
                if status.success()
                    || status.code() == Some(INTERRUPTED)
                    || status.signal() == Some(SIGINT) =>
            {
                return Ok(())
            }
            // The cursor can be anywhere, and the terminal still raw.
            Ok(status) => write!(terminal, "\r\nIt ended with {status}.\r\n"),
            Err(error) => writeln!(terminal, "It could not be started: {error}"),
        }
    };
    let _ = write!(terminal, "Press Enter to close this window. ");
    td_pty::await_enter(&mut terminal);
    Ok(())
}

// NAME spells the bound.
const _: () = assert!(NAME_BYTES == 64);
// LONG as well.
const _: () = assert!(MAX_WEB_LINK == 8192);

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;
    use std::time::Duration;
    use td_fs::TempDir;
    use td_pty::Pty;

    const HOME: &str = "/home/tester";

    fn account(home: &Path) -> Account {
        Account {
            uid: 1000,
            name: "tester".into(),
            home: home.to_str().unwrap().into(),
        }
    }

    /// A home whose launcher file holds `text`.
    fn home(text: &[u8]) -> TempDir {
        let home = TempDir::new("td-term-entries").unwrap();
        std::fs::create_dir(home.path().join(".config")).unwrap();
        std::fs::write(home.path().join(FILE), text).unwrap();
        home
    }

    fn split(command: &str) -> Result<Vec<String>, &'static str> {
        words(&UNLIMITED, command, HOME)
    }

    fn listed(home: &Path) -> (u32, Vec<String>) {
        let mut bytes = Vec::new();
        write_names(&account(home), &mut bytes).unwrap();
        let listing = entry_names::Listing::parse(&bytes).unwrap();
        (listing.wrong, listing.names().map(str::to_string).collect())
    }

    #[test]
    fn a_line_says_how_what_and_which() {
        let read = |line| entry(line).unwrap().unwrap();
        let first = read("  terminal\tBox 2 Codex =  td-mux connect tdbox2 codex \r");
        assert_eq!(
            first,
            Entry {
                kind: Kind::Terminal,
                name: "Box 2 Codex",
                command: "td-mux connect tdbox2 codex",
            }
        );
        // Only the first `=` parts them.
        let second = read("window n = env A=b prog");
        assert_eq!((second.kind, second.name), (Kind::Window, "n"));
        assert_eq!(second.command, "env A=b prog");
        for nothing in ["", "   ", "\r", "# terminal a = b", "  # x"] {
            assert_eq!(entry(nothing), Ok(None), "{nothing:?}");
        }
        for (line, why) in [
            ("terminal", KIND),
            ("Web Forge = https://example.org/", KIND),
            ("app Forge = firefox", KIND),
            ("Terminal a = b", KIND),
            ("terminals a = b", KIND),
            ("a = b", KIND),
            ("terminal a b", EQUALS),
            ("terminal = b", NAME),
            ("terminal --command = b", NAME),
            ("terminal B\u{fc}ro = b", NAME),
            ("terminal \u{202e}a = b", NAME),
            ("terminal a\x1b[2J = b", CONTROL),
            ("terminal a = b\0c", CONTROL),
        ] {
            assert_eq!(entry(line), Err(why), "{line:?}");
        }
        let long = "x".repeat(NAME_BYTES);
        assert!(entry(&format!("terminal {long} = b")).is_ok());
        assert_eq!(entry(&format!("terminal {long}x = b")), Err(NAME));
    }

    #[test]
    fn a_web_line_holds_one_link_the_portal_takes_as_it_is_written() {
        let link = "https://e.example/a?b=c&d=$x;*#'e";
        let line = format!("web  My page =  {link}\r");
        let read = entry(&line).unwrap().unwrap();
        assert_eq!((read.kind, read.name), (Kind::Web, "My page"));
        assert_eq!(runs(&UNLIMITED, &read, HOME).unwrap(), [link]);
        let long = |n: usize| format!("http://e/{}", "x".repeat(n - "http://e/".len()));
        let text = format!(
            "web a = {}\nweb b = {}\nweb c =\nweb d = file:///etc/passwd\nweb e = https://e/ f\n\
             web f = javascript:alert(1)\nweb g = 'https://e/'\nweb h = -https://e/\n\
             web i = td-mux://box2/codex\nweb j = https://\nweb k = HTTPS://e\n",
            long(MAX_WEB_LINK),
            long(MAX_WEB_LINK + 1),
        );
        let found = entries(&UNLIMITED, text.as_bytes(), HOME).unwrap();
        let good: Vec<_> = found.good.iter().map(|entry| entry.name).collect();
        assert_eq!(good, ["a", "k"]);
        let wrong = (3..=10).map(|line| (line, LINK));
        let wrong: Vec<_> = [(2, LONG)].into_iter().chain(wrong).collect();
        assert_eq!(found.wrong, wrong);
    }

    #[test]
    fn a_command_is_quoted_as_on_a_command_line_and_no_shell_reads_it() {
        for (command, expected) in [
            ("a  b\tc", &["a", "b", "c"][..]),
            ("a 'b  c' \"d e\" f\\ g", &["a", "b  c", "d e", "f g"]),
            ("a '' \"\"", &["a", "", ""]),
            ("a b'c'\"d\"e", &["a", "bcde"]),
            (
                "a '$(id) \\n \"' \"it's \\\"x\\\" \\$H \\n\"",
                &["a", "$(id) \\n \"", "it's \"x\" $H \\n"],
            ),
            ("a \\; \\' '|'", &["a", ";", "'", "|"]),
            (
                "~/bin/x ~ ~/'a b' '~' a~ x#y",
                &[
                    "/home/tester/bin/x",
                    "/home/tester",
                    "/home/tester/a b",
                    "~",
                    "a~",
                    "x#y",
                ],
            ),
            ("a B\u{fc}ro -x --y=z", &["a", "B\u{fc}ro", "-x", "--y=z"]),
        ] {
            assert_eq!(split(command).unwrap(), expected, "{command}");
        }
        for (command, why) in [
            ("a 'b", OPEN),
            ("a \"b", OPEN),
            ("a \"b\\", OPEN),
            ("a \\", BACKSLASH),
            ("", COMMAND),
            ("'' a", COMMAND),
            ("a | b", SHELL),
            ("a && b", SHELL),
            ("a; b", SHELL),
            ("a > b", SHELL),
            ("a < b", SHELL),
            ("a $HOME", SHELL),
            ("a \"$HOME\"", SHELL),
            ("a `id`", SHELL),
            ("a \"`id`\"", SHELL),
            ("a (b)", SHELL),
            ("a *.md", SHELL),
            ("a b?", SHELL),
            ("a [b]", SHELL),
            ("a # b", SHELL),
            ("a ~root/x", SHELL),
        ] {
            assert_eq!(split(command), Err(why), "{command}");
        }
        assert_eq!(words(&Alloc::new(0), "a", HOME), Err(MEMORY));
    }

    #[test]
    fn good_lines_are_listed_beside_wrong_ones_and_the_first_is_named() {
        let home = home(
            b"# mine\n\nterminal One = a\nwindow Two\nwindow Two = b\n\xff\nterminal one = c\n\
              terminal Three = a | b\nterminal Four = d",
        );
        assert_eq!(
            listed(home.path()),
            (4, vec!["One".into(), "Two".into(), "Four".into()])
        );
        let file = std::fs::read(home.path().join(FILE)).unwrap();
        let found = entries(&UNLIMITED, &file, HOME).unwrap();
        assert_eq!(
            found.wrong,
            [(4, EQUALS), (6, TEXT), (7, TWICE), (8, SHELL)]
        );
        // The second `one` is the wrong one: the name still means the first.
        assert_eq!(find(home.path().to_str().unwrap(), "One").unwrap().1, ["a"]);
    }

    #[test]
    fn no_file_lists_nothing_and_an_unreadable_one_says_so() {
        let bare = TempDir::new("td-term-entries").unwrap();
        assert_eq!(listed(bare.path()), (0, vec![]));
        let home = home(b"terminal a = b\n");
        let file = home.path().join(FILE);
        assert_eq!(listed(home.path()), (0, vec!["a".into()]));
        // Kept elsewhere, behind a link.
        let kept = home.path().join("kept");
        std::fs::rename(&file, &kept).unwrap();
        std::os::unix::fs::symlink(&kept, &file).unwrap();
        assert_eq!(listed(home.path()), (0, vec!["a".into()]));
        // A link to nothing is a file that cannot be read, not no file.
        std::fs::remove_file(&kept).unwrap();
        assert_eq!(listed(home.path()), (WHOLE_FILE, vec![]));
        let why = find(home.path().to_str().unwrap(), "a").unwrap_err();
        assert!(why.ends_with("it is a link to nothing"), "{why}");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert_eq!(listed(home.path()), (WHOLE_FILE, vec![]));
        std::fs::remove_dir(&file).unwrap();
        // Nothing here waits for a device to say something.
        std::os::unix::fs::symlink("/dev/zero", &file).unwrap();
        assert_eq!(listed(home.path()), (WHOLE_FILE, vec![]));
        std::fs::remove_file(&file).unwrap();
        let mut large = b"terminal a = b\n#".to_vec();
        large.resize(FILE_BYTES as usize, b'x');
        std::fs::write(&file, &large).unwrap();
        assert_eq!(listed(home.path()), (0, vec!["a".into()]));
        large.push(b'x');
        std::fs::write(&file, &large).unwrap();
        assert_eq!(listed(home.path()), (WHOLE_FILE, vec![]));
        let why = find(home.path().to_str().unwrap(), "a").unwrap_err();
        assert!(why.contains("exceeds 1048576 bytes"), "{why}");
    }

    #[test]
    fn a_full_card_keeps_its_names_and_names_the_line_past_them() {
        let line = |n: usize| format!("terminal {n:0NAME_BYTES$} = a\n");
        let most = (LISTING_BYTES - 4) / (NAME_BYTES + 1);
        assert_eq!(most, 62);
        let fits: String = (0..most).map(line).collect();
        let home = home(fits.as_bytes());
        let (wrong, names) = listed(home.path());
        assert_eq!((wrong, names.len()), (0, most));
        // A shorter one below would fit, but the card would then lack a name
        // from the middle of the file. A second line of a name says that.
        let text = format!("{fits}{}terminal short = a\n{}", line(most), line(0));
        std::fs::write(home.path().join(FILE), &text).unwrap();
        let (wrong, names) = listed(home.path());
        assert_eq!((wrong, names.len()), (most as u32 + 1, most));
        let found = entries(&UNLIMITED, text.as_bytes(), HOME).unwrap();
        let past = most as u32 + 1;
        assert_eq!(
            found.wrong,
            [(past, ROOM), (past + 1, ROOM), (past + 2, TWICE)]
        );
        // The last byte is room too.
        let rest = LISTING_BYTES - 4 - most * (NAME_BYTES + 1) - 1;
        let text = format!("{fits}terminal {:s>rest$} = a\n", "");
        std::fs::write(home.path().join(FILE), text).unwrap();
        let (wrong, names) = listed(home.path());
        assert_eq!((wrong, names.len()), (0, most + 1));
    }

    #[test]
    fn a_name_runs_its_own_line_as_it_is_now_or_says_it_is_gone() {
        let home = home(b"terminal One = a\nterminal Two = b\n");
        let at = home.path().to_str().unwrap();
        let shown = Path::new("/run/wayland-0");
        let started = |name: &str| start(&account(home.path()), name, shown).unwrap().unwrap();
        assert_eq!(started("Two"), ["/bin/td-term", "hold", "--", "b"]);
        // Another line in its place, and its command another.
        std::fs::write(
            home.path().join(FILE),
            "terminal Two = 'c d' ~/e\nterminal One = f\n",
        )
        .unwrap();
        let e = format!("{at}/e");
        assert_eq!(started("Two"), ["/bin/td-term", "hold", "--", "c d", &e]);
        std::fs::write(home.path().join(FILE), "terminal One = f\nterminal Two\n").unwrap();
        let told = started("Two");
        assert_eq!(told[..3], ["/bin/td-term", "hold", "--say"]);
        let said = told[3].to_str().unwrap();
        assert!(
            said.starts_with("Two: ~/.config/td-launcher no longer has this entry.")
                && said.contains("Line 2 there is wrong"),
            "{said}"
        );
        // Another case is another name.
        assert_eq!(started("one")[2], "--say");
        std::fs::remove_file(home.path().join(FILE)).unwrap();
        assert_eq!(started("One")[2], "--say");
    }

    #[test]
    fn a_window_has_a_terminal_child_s_environment_without_the_terminal() {
        let home = home(b"window Gone = td-no-such-program\n");
        let account = account(home.path());
        let words = ["td-editor".to_string(), "a b".to_string()];
        let command = window(&account, &words, Path::new("/run/wayland-0")).unwrap();
        assert_eq!(command.get_program(), "td-editor");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["a b"]);
        assert_eq!(command.get_current_dir(), Some(home.path()));
        let value = |name: &str| {
            command
                .get_envs()
                .find(|(key, _)| *key == name)
                .and_then(|(_, value)| value)
                .map(|value| value.to_str().unwrap().to_string())
        };
        let at = home.path().display();
        assert_eq!(value("PATH"), Some(format!("/bin:{at}/.local/bin")));
        assert_eq!(value("WAYLAND_DISPLAY").as_deref(), Some("/run/wayland-0"));
        assert_eq!(value("XDG_RUNTIME_DIR").as_deref(), Some("/run/user/1000"));
        for name in TERMINAL_ONLY {
            assert_eq!(value(name), None);
        }
        // What cannot be started leaves its reason in a terminal.
        let shown = Path::new("/run/wayland-0");
        let told = start(&account, "Gone", shown).unwrap().unwrap();
        assert_eq!(told[2], "--say");
        let said = told[3].to_str().unwrap();
        assert!(said.contains("td-no-such-program could not be started: No such file"));
    }

    /// td-open is told what a program typed in a terminal window is, and the
    /// session's bus as well.
    #[test]
    fn a_page_is_opened_by_a_program_that_finds_the_session() {
        let home = home(b"web My page = https://e.example/?a=b&c\n");
        let account = account(home.path());
        let shown = Path::new("/run/wayland-0");
        let says = "[ -z \"$TERM$COLORTERM$TERMINFO\" ] || exit 1\n\
                    echo \"$2 $3 $DBUS_SESSION_BUS_ADDRESS $WAYLAND_DISPLAY $USER $PATH\" > told";
        let (_scratch, desktop) = entry_web::tests::desktop(&["ok\n"], says);
        let started = start_on(&desktop, &account, "My page", shown);
        assert_eq!(started, Ok(None));
        let at = home.path().display();
        assert_eq!(
            std::fs::read_to_string(home.path().join("told")).unwrap(),
            format!(
                "web https://e.example/?a=b&c unix:path=/run/td-bus/1000/bus /run/wayland-0 \
                 tester /bin:{at}/.local/bin\n"
            )
        );
        // Whatever kept it from opening is in a terminal.
        let (_scratch, desktop) = entry_web::tests::desktop(&["error no\n"], "");
        let told = start_on(&desktop, &account, "My page", shown);
        assert_eq!(
            told.unwrap().unwrap(),
            [
                "/bin/td-term",
                "hold",
                "--say",
                "My page: td-web was not started: no"
            ]
        );
    }

    /// `held` on a terminal of its own: what is on it, and when it ends.
    struct Held {
        pty: Pty,
        output: mpsc::Receiver<Vec<u8>>,
        ended: mpsc::Receiver<Result<(), String>>,
        said: String,
    }

    impl Held {
        fn new(words: &[&str], home: &Path) -> Self {
            let pty = Pty::open().unwrap();
            let slave = pty.peer().unwrap();
            let words: Vec<OsString> = words.iter().map(OsString::from).collect();
            let environment = [("PATH".into(), search_path(home.to_str().unwrap()).into())];
            let (send, ended) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = send.send(held(slave, words, &environment));
            });
            let mut master = pty.master().try_clone().unwrap();
            let (send, output) = mpsc::channel();
            std::thread::spawn(move || {
                let mut bytes = [0; 256];
                while let Ok(count @ 1..) = master.read(&mut bytes) {
                    if send.send(bytes[..count].to_vec()).is_err() {
                        break;
                    }
                }
            });
            Self {
                pty,
                output,
                ended,
                said: String::new(),
            }
        }

        fn wait_for(&mut self, text: &str) {
            while !self.said.contains(text) {
                let more = self.output.recv_timeout(Duration::from_secs(30));
                let more = more.unwrap_or_else(|_| panic!("no {text:?} in {:?}", self.said));
                self.said.push_str(&String::from_utf8_lossy(&more));
            }
        }

        fn type_in(&self, bytes: &[u8]) {
            self.pty.master().write_all(bytes).unwrap();
        }

        fn end(&self) {
            let ended = self.ended.recv_timeout(Duration::from_secs(30));
            assert_eq!(ended, Ok(Ok(())), "{}", self.said);
        }
    }

    const ENTER: &str = "Press Enter to close this window.";

    /// A program in the person's own directory, found by its name.
    fn program(home: &Path, script: &str) {
        let bin = home.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let program = bin.join("td-entry-probe");
        std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_terminal_entry_can_ask_on_its_terminal_and_closes_after_success() {
        let home = home(b"");
        program(
            home.path(),
            "printf 'ask %s? ' \"$1\" > /dev/tty; read answer < /dev/tty; echo \"got $answer\"",
        );
        let mut held = Held::new(&[COMMAND_NEXT, "td-entry-probe", "a b"], home.path());
        held.wait_for("ask a b? ");
        held.type_in(b"yes\n");
        held.end();
        held.wait_for("got yes");
        assert!(!held.said.contains(ENTER), "{}", held.said);
    }

    #[test]
    fn a_failure_s_last_words_stay_until_enter() {
        let home = home(b"");
        program(home.path(), "echo last words; exit 7");
        for (words, said) in [
            (
                &[COMMAND_NEXT, "td-entry-probe"][..],
                "It ended with exit status: 7.",
            ),
            (
                &[COMMAND_NEXT, "td-no-such-program"],
                "It could not be started: ",
            ),
            // A command of that name is run, not said.
            (&[COMMAND_NEXT, SAY, "x"], "It could not be started: "),
            (&[SAY, "the reason"], "the reason"),
        ] {
            let mut held = Held::new(words, home.path());
            held.wait_for(ENTER);
            assert!(held.said.contains(said), "{}", held.said);
            std::thread::sleep(Duration::from_millis(700));
            assert!(held.ended.try_recv().is_err(), "{words:?} did not wait");
            held.type_in(b"\n");
            held.end();
        }
    }

    #[test]
    fn a_window_program_that_fails_is_told_and_one_that_ends_well_is_not() {
        let home = home(b"window Mine = td-entry-probe 'a b'\n");
        let started = || start(&account(home.path()), "Mine", Path::new("/run/wayland-0"));
        program(home.path(), "echo \"$PWD $1\" > ran");
        assert_eq!(started(), Ok(None));
        let ran = std::fs::read_to_string(home.path().join("ran")).unwrap();
        assert_eq!(ran, format!("{} a b\n", home.path().display()));
        for (script, said) in [
            ("exit 1", Some("Mine: it ended with exit status: 1.")),
            ("kill -KILL $$", Some("Mine: it ended with signal: 9")),
            ("kill -TERM $$", None),
        ] {
            program(home.path(), script);
            let told = started().unwrap();
            assert_eq!(told.is_some(), said.is_some(), "{script}: {told:?}");
            if let (Some(told), Some(said)) = (told, said) {
                assert_eq!(told[..3], ["/bin/td-term", "hold", "--say"]);
                assert!(told[3].to_str().unwrap().starts_with(said), "{told:?}");
            }
        }
    }

    #[test]
    fn control_c_ends_the_program_and_its_window_with_nothing_to_read() {
        let home = home(b"");
        program(home.path(), "echo ready; exec sleep 60");
        let mut held = Held::new(&[COMMAND_NEXT, "td-entry-probe"], home.path());
        held.wait_for("ready");
        held.type_in(b"\x03");
        held.end();
        assert!(!held.said.contains(ENTER), "{}", held.said);
    }

    #[test]
    fn closing_the_window_ends_the_command() {
        let home = home(b"");
        program(home.path(), "echo ready $$; exec sleep 60");
        let mut held = Held::new(&[COMMAND_NEXT, "td-entry-probe"], home.path());
        held.wait_for("ready ");
        held.wait_for("\n");
        let pid = held.said.split_whitespace().last().unwrap().to_string();
        let Held {
            pty, output, ended, ..
        } = held;
        // The reader has the last copy of the master and stops at its next read.
        drop(output);
        pty.master().write_all(b"x").unwrap();
        drop(pty);
        assert_eq!(ended.recv_timeout(Duration::from_secs(30)), Ok(Ok(())));
        assert!(!Path::new("/proc").join(pid).exists());
    }
}
