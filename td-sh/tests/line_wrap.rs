//! A command longer than the terminal is wide, typed into the shell on a real
//! PTY and read off the screen model that the editor's own tests use.
#![forbid(unsafe_code)]

use model::{Kind, Model, XTERM};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Child;
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::{Duration, Instant};
use td_pty as pty;

#[allow(dead_code)]
#[path = "../../td-sh-syntax/src/tests/line_draw_model.rs"]
mod model;

/// What the model takes from the editor it was written for: this, and the
/// width of a character, which is one of all those typed here.
#[allow(dead_code)]
struct Terminal {
    width: Option<u16>,
    height: Option<u16>,
    dumb: bool,
    single: bool,
    keeps: bool,
}

fn columns(_: char) -> usize {
    1
}

type Outcome = Result<(), Box<dyn std::error::Error>>;

const COLUMNS: u16 = 24;

struct Window {
    screen: Model,
    output: Receiver<pty::Output>,
    /// Read, and ending in part of an escape sequence.
    rest: String,
    terminal: pty::Pty,
    session: Child,
    directory: td_fs::TempDir,
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.session.kill();
        let _ = self.session.wait();
    }
}

/// Whether the text ends inside an escape sequence.
fn cut(text: &str) -> bool {
    let Some((_, last)) = text.rsplit_once('\x1b') else {
        return false;
    };
    match last.strip_prefix('[') {
        Some(rest) => !rest.contains(|c: char| c.is_ascii_alphabetic()),
        None => last.is_empty(),
    }
}

impl Window {
    /// An interactive shell with `$TERM` as `term`, and one line of output
    /// above its prompt.
    fn open(kind: Kind, term: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let directory = td_fs::TempDir::new("td-sh-line-wrap")?;
        let shell = Path::new(env!("CARGO_BIN_EXE_td-sh"));
        symlink(shell, directory.path().join("child"))?;
        let terminal = pty::Pty::open()?;
        terminal.resize(8, COLUMNS.into())?;
        let session = pty::spawn(
            &pty::ChildCommand {
                program: shell.into(),
                arguments: vec!["-c".into(), "echo above; exec ./child".into()],
                leads_session: true,
            },
            &[("PS1", "$ "), ("HISTFILE", ""), ("TERM", term)],
            directory.path(),
            terminal.peer()?,
        )?;
        let (send, output) = sync_channel(32);
        let _reader = pty::spawn_reader(terminal.master().try_clone()?, send, |o| o, || {})?;
        let mut window = Self {
            screen: Model::new(kind, COLUMNS.into(), 8),
            output,
            rest: String::new(),
            terminal,
            session,
            directory,
        };
        window.until("above\n$")?;
        Ok(window)
    }

    /// Read until the screen holds just `rows`.
    fn until(&mut self, rows: &str) -> Outcome {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = self.screen.text().join("\n");
            if text == rows {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.output.recv_timeout(left) {
                Ok(pty::Output::Bytes(bytes)) => {
                    self.rest.push_str(std::str::from_utf8(&bytes)?);
                    if !cut(&self.rest) {
                        self.screen.feed(&std::mem::take(&mut self.rest));
                    }
                }
                other => return Err(format!("{other:?}, waiting for\n{rows}\nwith\n{text}").into()),
            }
        }
    }

    fn keys(&mut self, keys: &[u8]) -> Outcome {
        use std::io::Write;
        self.terminal.master().write_all(keys)?;
        Ok(())
    }

    /// As a terminal does: the child learns the size before the rows move.
    fn resize(&mut self, columns: u16) -> Outcome {
        self.terminal.resize(8, columns.into())?;
        self.screen.resize(columns.into(), 8);
        Ok(())
    }
}

fn td() -> Kind {
    Kind {
        single: true,
        ..XTERM
    }
}

#[test]
fn a_long_command_wraps_and_its_output_is_below_it() -> Outcome {
    for (kind, term) in [(td(), "td-term"), (XTERM, "xterm-256color")] {
        let mut window = Window::open(kind, term)?;
        window.keys(b"echo one two three four five six")?;
        window.until("above\n$ echo one two three fou\nr five six")?;
        assert_eq!(window.screen.cursor(), (2, 10));
        // The rows are one line to the terminal, which copies them as one.
        assert!(!window.screen.wrapped(0));
        assert!(window.screen.wrapped(1));
        assert!(!window.screen.wrapped(2));
        // Edited in its first row, it moves in both.
        window.keys(b"\x01\x1bf -e")?;
        window.until("above\n$ echo -e one two three\nfour five six")?;
        // Enter with the cursor there still.
        window.keys(b"\r")?;
        window.until(
            "above\n$ echo -e one two three\nfour five six\none two three four five\nsix\n$",
        )?;
        assert!(window.screen.wrapped(1));
        assert!(!window.screen.wrapped(2));
    }
    Ok(())
}

#[test]
fn a_shorter_command_from_the_history_takes_the_rows_away() -> Outcome {
    let mut window = Window::open(td(), "td-term")?;
    window.keys(b"echo hi\r")?;
    window.until("above\n$ echo hi\nhi\n$")?;
    window.keys(b"one two three four five six")?;
    window.until("above\n$ echo hi\nhi\n$ one two three four fiv\ne six")?;
    window.keys(b"\x1b[A")?;
    window.until("above\n$ echo hi\nhi\n$ echo hi")?;
    window.keys(b"\x1b[B")?;
    window.until("above\n$ echo hi\nhi\n$ one two three four fiv\ne six")?;
    Ok(())
}

/// td's terminal leaves the rows as they are when it is resized, and the next
/// key draws the line for the new width with nothing of it lost or left.
#[test]
fn a_resized_window_has_the_whole_command_at_the_next_key() -> Outcome {
    let mut window = Window::open(td(), "td-term")?;
    let typed = b"one two three four five six seven eight nine";
    window.keys(typed)?;
    window.until("above\n$ one two three four fiv\ne six seven eight nine")?;
    for (columns, rows) in [
        (
            15,
            "above\n$ one two three\n four five six\nseven eight nin\ne!",
        ),
        (
            40,
            "above\n$ one two three four five six seven eigh\nt nine!!",
        ),
        (
            60,
            "above\n$ one two three four five six seven eight nine!!!",
        ),
        (
            24,
            "above\n$ one two three four fiv\ne six seven eight nine!!\n!!",
        ),
    ] {
        window.resize(columns)?;
        window.keys(b"!")?;
        window.until(rows)?;
    }
    Ok(())
}

/// Text without a line end is on the screen still when the prompt comes, and
/// what Ctrl-D ended has all of it.
#[test]
fn a_prompt_goes_below_output_that_ended_without_a_line_end() -> Outcome {
    for (kind, term) in [(td(), "td-term"), (XTERM, "xterm-256color")] {
        let mut window = Window::open(kind, term)?;
        window.keys(b"printf %s one-two-three-four-five-six\r")?;
        window.until(
            "above\n$ printf %s one-two-thre\ne-four-five-six\none-two-three-four-five-\nsix\n$",
        )?;
        window.keys(b"cat >f\r")?;
        window.until(
            "above\n$ printf %s one-two-thre\ne-four-five-six\none-two-three-four-five-\nsix\n$ cat >f",
        )?;
        // Typed before the editor has given the terminal back, Ctrl-D would be
        // a character to the command.
        let file = window.directory.path().join("f");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !file.exists() {
            assert!(Instant::now() < deadline, "the command did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        window.keys(b"a line of thirty characters...")?;
        window.keys(b"\x04\x04")?;
        let screen = "above\n$ printf %s one-two-thre\ne-four-five-six\n\
             one-two-three-four-five-\nsix\n$ cat >f\na line of thirty charact\ners...\n$";
        window.until(screen)?;
        // The prompt is no part of the line above it, to td's terminal.
        assert_eq!(window.screen.wrapped(7), term != "td-term");
        // Drawn again for each key, it leaves the row above alone.
        window.keys(b"ls")?;
        window.until(&format!("{screen} ls"))?;
        window.keys(b"\x15")?;
        window.until(screen)?;
        assert_eq!(std::fs::read(file)?, b"a line of thirty characters...");
    }
    Ok(())
}
