//! The interactive line editor: the one caller of the terminal surface.
//!
//! Without it td-sh's prompt is whatever the kernel's canonical line discipline
//! gives — no cursor movement and no history. The editor clears `ISIG` as well as
//! `ICANON`/`ECHO` (see `term.rs`), so that Ctrl-C arrives as a byte this module
//! can act on, in its place among the others typed. Raw mode is taken PER LINE
//! and dropped before the command runs, so a running child still gets the
//! ordinary Ctrl-C.
//!
//! Ctrl-C while a command is RUNNING is a different problem and not this
//! module's: the terminal signals the whole foreground group, so it reaches the
//! shell beside the command, and `interrupt.rs` is what answers it.
//!
//! History is per PHYSICAL LINE, as ash's is: recalling a three-line `for` loop
//! takes three Ups, and a line from a unit later abandoned with Ctrl-C is still
//! in it. Keeping whole units instead needs the parser's idea of where one ends,
//! which the editor deliberately does not have.
//!
//! A paste is taken WHOLE, on a terminal that marks one ("bracketed paste"), and
//! its lines are then run one after another from here. Left in the terminal, the
//! lines after `ssh host` would be read by ssh as its own input. Text that comes
//! without the marks is still typed input, and still the next reader's.
//!
//! The line wraps onto further rows as readline's does. `line_draw` owns the
//! rows; this module gives it the text, the cursor and the terminal's size as
//! each key finds it, and the line it draws for one key goes out in one write.

use crate::context::{self, Context, Title};
use crate::line_draw::{Painter, Terminal};
use crate::line_edit::{
    character, effective_uid_in, escape, render_prompt, step_back, step_forward, word_back,
    word_forward, word_start, Escape, Key, PromptFacts, PASTE_END,
};
use std::io::{IsTerminal, Read, Seek, Write};
use std::num::NonZeroUsize;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::complete;
use crate::exec::Shell;
use crate::interrupt::Interrupts;
use crate::term;

/// What a read ended with.
#[derive(Debug)]
pub enum Input {
    /// A complete line, without its newline.
    Line(String),
    /// End of input — Ctrl-D on an empty line, or a closed stdin.
    Eof,
    /// Ctrl-C: throw the line away and prompt again.
    Interrupted,
}

/// Editing state that outlives one line: the history, and where the operator has
/// browsed to in it.
pub struct Editor {
    history: Vec<String>,
    /// How many lines are kept, in memory and in the file. `HISTFILESIZE`
    /// names it, and `HISTORY_DEFAULT` is kept when it does not.
    ///
    /// NON-ZERO in the type, because `remember` drops the oldest line by index
    /// when the list is full and `remove(0)` on an empty one is a panic in a
    /// crate that aborts on those. `HISTFILESIZE` floors at one, so this is a
    /// bound the type keeps rather than a bug being fixed.
    max: NonZeroUsize,
    /// Where the history outlives the session, and how many lines this session
    /// believes are in that file. `None` when nothing is persisted, which is
    /// every non-interactive shell and any one that cannot name a file.
    hist: Option<HistoryFile>,
    /// What the kill keys took, for Ctrl-Y to put back. On the EDITOR rather
    /// than on a line, because readline's outlives the line that filled it:
    /// killing on one line and yanking on the next is what makes it a way to
    /// move text between commands rather than only within one.
    kill: String,
    /// What is known of the terminal without asking it: everything but its
    /// size.
    terminal: Terminal,
    /// The part of a paste that has not been read as a line yet.
    paste: Paste,
}

/// Pasted text waiting to be read, its line ends all `\n`.
#[derive(Default)]
struct Paste {
    text: String,
    /// Where the next line starts.
    at: usize,
    /// How many bytes at the end of `text` were already on the line, after the
    /// cursor, when the paste came.
    after: usize,
}

impl Paste {
    /// The next whole line, or `None` when no more end in a newline. What cannot
    /// be stored is dropped with everything after it: running on past a missing
    /// line would run something nobody pasted.
    fn line(
        &mut self,
        admission: &dyn crate::allocation::Reservations,
    ) -> Result<Option<String>, &'static str> {
        let rest = self.text.get(self.at..).unwrap_or_default();
        let Some((line, _)) = rest.split_once('\n') else {
            return Ok(None);
        };
        let copy = crate::allocation::string_in(admission, line).map_err(|_| PASTE_DROPPED);
        self.at = self.at.saturating_add(line.len()).saturating_add(1);
        // Not held for as long as the last command runs.
        if copy.is_err() || self.at >= self.text.len() {
            *self = Self::default();
        }
        copy.map(Some)
    }

    /// The text after the last newline, left for the operator to finish, and
    /// where the cursor goes in it.
    fn rest(
        &mut self,
        admission: &dyn crate::allocation::Reservations,
    ) -> Result<Option<(String, usize)>, &'static str> {
        let paste = std::mem::take(self);
        if paste.at == 0 && !paste.text.is_empty() {
            let cursor = paste.text.len().saturating_sub(paste.after);
            return Ok(Some((paste.text, cursor)));
        }
        let rest = paste.text.get(paste.at..).unwrap_or_default();
        if rest.is_empty() {
            return Ok(None);
        }
        let cursor = rest.len().saturating_sub(paste.after);
        crate::allocation::string_in(admission, rest)
            .map(|rest| Some((rest, cursor)))
            .map_err(|_| PASTE_DROPPED)
    }
}

struct HistoryFile {
    path: PathBuf,
    /// Counted rather than measured: nothing but the trim threshold reads it,
    /// and the only way to measure it is to read the file, which is the very
    /// work the threshold exists to do rarely.
    lines: usize,
    /// Set when the file was found ending mid-line, so the next append writes
    /// a newline first rather than gluing its command onto the fragment.
    unterminated: bool,
}

/// Ask the terminal to mark pasted text, and to stop.
const PASTE_MARKS_ON: &[u8] = b"\x1b[?2004h";
const PASTE_MARKS_OFF: &[u8] = b"\x1b[?2004l";

/// The longest paste taken. A longer one is refused whole, since running the
/// first part of a script is worse than running none of it.
const PASTE_MAX: usize = 1 << 20;

/// How many lines of history to keep when `HISTFILESIZE` does not say: months
/// of commands, in about a megabyte of an interactive shell's memory. A
/// default and not a ceiling, where busybox clamps to its `MAX_HISTORY`.
const HISTORY_DEFAULT: usize = 10_000;

/// How far the file may run past what is kept before it is rewritten:
/// trimming on every command would turn one append into a whole-file read and
/// rewrite. Three times what is kept, which is busybox's number, and at most
/// this many lines, past which waiting longer saves nothing.
const TRIM_SLACK_MAX: usize = 5_000;

fn trim_slack(max: usize) -> usize {
    max.saturating_mul(3).min(TRIM_SLACK_MAX)
}

/// `HISTORY_DEFAULT` as the type the editor holds it in. `match` rather than
/// `unwrap_or`, which is not const yet.
const DEFAULT_MAX: NonZeroUsize = match NonZeroUsize::new(HISTORY_DEFAULT) {
    Some(n) => n,
    None => NonZeroUsize::MIN,
};

/// The most of a history file that is read into memory, from its end: what a
/// shell's start can cost when `HISTFILE` names something else. The default
/// number of lines fits at 1,600 bytes each, where a command has about 50.
const HISTORY_READ_MAX: u64 = 16 << 20;
const HISTORY_PARTIAL: &str =
    "td-sh: HISTFILE is over 16 MiB: only its newest 16 MiB are loaded, the file keeps the rest";

impl Editor {
    pub fn new() -> Self {
        Self {
            history: Vec::new(),
            max: DEFAULT_MAX,
            hist: None,
            kill: String::new(),
            terminal: Terminal::default(),
            paste: Paste::default(),
        }
    }

    /// Take what `$TERM` says about the terminal the line is drawn on.
    pub fn set_terminal(&mut self, term: Option<&str>) {
        self.terminal = Terminal {
            dumb: term == Some("dumb"),
            // td's own terminal has no wide cells and gives a mark its own, and
            // does not reflow.
            single: term == Some("td-term"),
            keeps: term == Some("td-term"),
            ..Terminal::default()
        };
    }

    /// Forget the lines of a paste that have not run yet, and say how many
    /// commands they held.
    pub fn discard_paste(&mut self) -> usize {
        let paste = std::mem::take(&mut self.paste);
        let rest = paste.text.get(paste.at..).unwrap_or_default();
        rest.lines().filter(|line| !line.trim().is_empty()).count()
    }

    /// Take the session's history file: load what is in it, and append every
    /// line entered from here on.
    ///
    /// Resolved ONCE, as ash resolves it once at the top of an interactive
    /// session (ash.c:14802) — assigning `HISTFILE` later does not move the
    /// file, here or there. When nobody set it the default is written BACK
    /// into the variable, so `echo $HISTFILE` names the file that is in use
    /// rather than nothing.
    pub fn open_history(&mut self, sh: &mut Shell) {
        self.max = history_size(sh);
        let max = self.max.get();
        let Some(path) = history_path(sh) else {
            return;
        };
        // A file that cannot be read is still the file to append to: it may be
        // unreadable this instant and writable the next, and refusing to keep
        // history because of one failed open would be the worse answer.
        let loaded = read_history(&path, max, HISTORY_READ_MAX);
        if let Some(l) = &loaded {
            self.history.clone_from(&l.kept);
            if l.partial(max) {
                let _ = writeln!(std::io::stderr(), "{HISTORY_PARTIAL}");
            }
        }
        self.hist = Some(HistoryFile {
            path,
            lines: loaded.as_ref().map_or(0, |l| l.lines(max)),
            unterminated: loaded.is_some_and(|l| !l.terminated),
        });
    }

    /// Read one line, editing it in place when stdin is a terminal that will
    /// enter raw mode, and falling back to the kernel's own line discipline when
    /// it is not. The fallback is not an error path: a serial console that will
    /// not take `TCSETS` should still get a working shell.
    /// `interruptible` is false when the shell has `trap '' INT` in force: the
    /// signal the keystroke stands in for is IGNORED, so the keystroke must be
    /// too. Passed in rather than read from the kernel because the trap table is
    /// the shell's own record of what the operator asked for, and reading it
    /// here would make this a fourth caller of the syscall module.
    /// `comp` is what Tab may offer, passed in for the same reason `Keys` is:
    /// a test must be able to state the whole world.
    pub fn read(
        &mut self,
        prompt: &str,
        interruptible: bool,
        comp: &complete::Source<'_>,
    ) -> Input {
        let outcome = match self.read_pasted(prompt, comp) {
            Some(line) => Input::Line(line),
            None => self.read_line(prompt, interruptible, comp),
        };
        // ONE place a line is remembered, so the cooked fallback keeps history
        // too. It used to be inside the raw path, past three early returns, and
        // a terminal that would not take `TCSETS` therefore had an operator
        // typing commands that reached neither Ctrl-P nor the file.
        if let Input::Line(text) = &outcome {
            self.remember(text);
        }
        outcome
    }

    /// A whole line a paste still holds, shown as if it had been typed. Before
    /// raw mode and the paste marks, neither of which it needs: another paste
    /// arriving meanwhile must not be marked for the command this line starts.
    fn read_pasted(&mut self, prompt: &str, comp: &complete::Source<'_>) -> Option<String> {
        let taken = self.paste.line(comp.admission).transpose()?;
        let mut out = sink();
        match taken {
            Ok(line) => {
                if let Some(out) = &mut out {
                    let mut view = View::new(self.terminal, comp.admission);
                    view.measure(term::size(out.as_fd()));
                    view.start();
                    view.show(prompt, &line, line.len());
                    view.end(out, prompt, &line, "\n");
                    view.flush(out);
                }
                Some(line)
            }
            Err(why) => {
                if let Some(out) = &mut out {
                    let _ = writeln!(out, "{why}");
                }
                None
            }
        }
    }

    /// Without the editor there is no line for the end of a paste to wait on.
    fn read_cooked(&mut self, prompt: &str, interruptible: bool) -> Input {
        self.discard_paste();
        read_cooked(prompt, interruptible)
    }

    fn read_line(
        &mut self,
        prompt: &str,
        interruptible: bool,
        comp: &complete::Source<'_>,
    ) -> Input {
        let stdin = std::io::stdin();
        // An UNBUFFERED handle on the same file description, taken before raw
        // mode so a failure here needs no unwind. `std::io::Stdin` is a
        // `BufReader`, and in raw mode one read returns everything available --
        // so an unmarked `head -1\ndata\n` would land ENTIRELY in the shell's own
        // buffer and the child would never see `data`, which canonical mode
        // could not do because it returns at most one line per read. One syscall
        // per keystroke is the right trade for a key at a time, and it leaves
        // the rest of the input in the KERNEL where the next reader finds it.
        let Ok(dup) = stdin.as_fd().try_clone_to_owned() else {
            return self.read_cooked(prompt, interruptible);
        };
        let mut src = std::fs::File::from(dup);
        let Some(mut out) = sink() else {
            return self.read_cooked(prompt, interruptible);
        };
        let Ok(raw) = term::raw(stdin.as_fd()) else {
            return self.read_cooked(prompt, interruptible);
        };
        let tty = stdin.as_fd();
        // A second dup of the SINK for the size probe: `edit` holds the sink
        // mutably, and the size has to come from the terminal being drawn on
        // rather than the one being read -- they are the same descriptor in
        // every ordinary session and different ones the moment stdout is not a
        // terminal. If the dup fails there is still a terminal to ask.
        let probe = out.try_clone().ok();
        let mut next = || next_byte(&mut src);
        let mut size = || match &probe {
            Some(f) => term::size(f.as_fd()),
            None => term::size(tty),
        };
        let mut keys = Keys {
            next: &mut next,
            size: &mut size,
            // The two bytes the DRIVER owns, so `stty intr '^X'` moves them.
            intr: raw.intr(),
            eof: raw.eof(),
        };
        // Only while a line is edited, so a command never meets the marks.
        let _ = out.write_all(PASTE_MARKS_ON);
        let outcome = self.edit(prompt, &mut keys, &mut out, interruptible, comp);
        let _ = out.write_all(PASTE_MARKS_OFF);
        // Put the terminal back BEFORE the newline that ends the line, so what
        // follows — a command's output, or the next prompt — starts on a
        // terminal in its own mode rather than in the editor's.
        drop(raw);
        if matches!(outcome, Input::Line(_)) {
            let _ = writeln!(out);
        }
        outcome
    }

    /// Keep `text` in the history: a line identical to the previous one is not
    /// kept twice, as ash does, and a blank one is not kept at all. That second
    /// rule is slightly wider than busybox's, which drops only a line of zero
    /// length — a line of spaces is not a command, and keeping it would make it
    /// the first thing Ctrl-P offers.
    fn remember(&mut self, text: &str) {
        if text.trim().is_empty() || self.history.last().map(String::as_str) == Some(text) {
            return;
        }
        if self.history.len() >= self.max.get() {
            self.history.remove(0);
        }
        self.history.push(text.to_string());
        self.append(text);
    }

    /// Append the line to the history file, if there is one.
    ///
    /// APPEND, per line, rather than rewriting the file when the shell exits:
    /// two shells open at once then INTERLEAVE their lines instead of the one
    /// that exits last discarding everything the other did. It is also what
    /// survives a shell that is killed rather than exited. busybox's default
    /// build does exactly this (lineedit.c:1608) and its `SAVE_ON_EXIT` option
    /// is what gives both up.
    fn append(&mut self, text: &str) {
        let max = self.max.get();
        let Some(h) = self.hist.as_mut() else {
            return;
        };
        // ONE write of the line and its newline together: `O_APPEND` makes a
        // single write atomic against a concurrent appender, and two writes
        // would let another shell's line land between them.
        let mut buf = String::with_capacity(text.len().saturating_add(2));
        // A file left ending mid-line -- edited by hand, or cut short by a
        // full disk -- gets that line ended first, or this command is glued
        // onto the fragment and the pair reads back as one command nobody
        // typed. Once, since everything after this writes its own newline.
        if std::mem::take(&mut h.unterminated) {
            buf.push('\n');
        }
        buf.push_str(text);
        buf.push('\n');
        // 0600 because a shell history is a record of what someone typed,
        // passwords on argv included; busybox opens it with the same mode.
        let opened = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&h.path);
        let Ok(mut f) = opened else {
            return;
        };
        if f.write_all(buf.as_bytes()).is_err() {
            return;
        }
        h.lines = h.lines.saturating_add(1);
        if h.lines > max.saturating_add(trim_slack(max)) {
            if let Some(n) = rewrite_history(&h.path, max, HISTORY_READ_MAX) {
                h.lines = n;
            }
        }
    }

    /// Take `text` into the kill buffer, and say whether anything was taken.
    ///
    /// `before` is whether the text came from BEFORE the cursor, which is what
    /// decides the side an accumulating kill lands on: readline appends a
    /// forward kill and prepends a backward one, so `^W ^W` yanks the two words
    /// back in the order they were typed rather than reversed. `run` is whether
    /// the previous keystroke was itself a kill; without it every kill would
    /// stand alone and the buffer could only ever hold one.
    ///
    /// A kill that takes NOTHING leaves the buffer alone -- `^K` at the end of
    /// a line must not throw away what is in it -- and `false` here is what
    /// then ends the run, both measured against bash 5.2.
    fn kill_text(&mut self, text: &str, before: bool, run: bool) -> bool {
        if text.is_empty() {
            return false;
        }
        if !run {
            self.kill.clear();
        }
        // Index 0 is a character boundary in every string, so the prepend
        // cannot be the panicking half of `insert_str`.
        match before {
            true => self.kill.insert_str(0, text),
            false => self.kill.push_str(text),
        }
        true
    }

    fn edit<W: Write>(
        &mut self,
        prompt: &str,
        keys: &mut Keys<'_>,
        out: &mut W,
        interruptible: bool,
        src: &complete::Source<'_>,
    ) -> Input {
        let mut buf = String::new();
        // The cursor as a BYTE index, always on a character boundary.
        let mut pos = 0usize;
        // Where in the history the operator has browsed to. `len()` is "the line
        // being typed"; the draft is parked here so browsing away and back does
        // not lose it.
        let mut browse = self.history.len();
        let mut draft = String::new();
        // A byte an escape sequence turned out not to want, re-dispatched on the
        // next turn: ESC followed by Enter must submit the line, not eat it.
        let mut pending: Option<u8> = None;
        // Whether the LAST keystroke was a Tab, which is what makes the second
        // one a listing. Cleared by every other key, as ash's `lastWasTab` is.
        let mut last_tab = false;
        // Whether the last keystroke was a kill that took something, which is
        // what makes the next one ACCUMULATE rather than replace. Local to the
        // line, unlike the buffer itself: bash starts a fresh run on a new
        // line even though the buffer survives.
        let mut last_kill = false;

        let mut view = View::new(self.terminal, src.admission);
        view.measure((keys.size)());
        view.start();
        loop {
            match self.paste.rest(src.admission) {
                Ok(Some((rest, cursor))) => {
                    buf = rest;
                    pos = cursor;
                }
                Ok(None) => {}
                Err(why) => view.refuse(out, prompt, &buf, why),
            }
            view.show(prompt, &buf, pos);
            if pending.is_none() {
                view.flush(out);
            }
            let Some(b) = pending.take().or_else(&mut *keys.next) else {
                // A closed stdin mid-line is end of input, not an empty line.
                view.end(out, prompt, &buf, "\n");
                view.flush(out);
                return Input::Eof;
            };
            // Asked at every key rather than once: td-sh installs no SIGWINCH
            // handler, and `TIOCGWINSZ` is cheap next to a key press, so this
            // is what makes a terminal resized mid-line redraw correctly.
            view.measure((keys.size)());
            let was_tab = std::mem::replace(&mut last_tab, false);
            let was_kill = std::mem::replace(&mut last_kill, false);
            // The two bytes the DRIVER owns come from the terminal's own
            // settings, so `stty intr '^X'` moves them; the editing keys below
            // are the conventional readline bindings rather than the driver's.
            if Some(b) == keys.intr {
                // Ignored signal, ignored keystroke: `trap '' INT` says SIGINT
                // does nothing, and this byte only stands in for SIGINT.
                if !interruptible {
                    continue;
                }
                // Just `\n`: the output flags are untouched, so ONLCR is still
                // turning it into a carriage return and line feed. The `^C` echo
                // is what tells the operator the keystroke was seen.
                view.end(out, prompt, &buf, "^C\n");
                view.flush(out);
                return Input::Interrupted;
            }
            if Some(b) == keys.eof {
                // End of input on an empty line, delete-forward otherwise — the
                // split every shell makes, so a stray Ctrl-D mid-line cannot end
                // the session.
                if buf.is_empty() {
                    // The newline is what stops the shell exiting with the
                    // cursor parked on the prompt it drew.
                    view.end(out, prompt, &buf, "\n");
                    view.flush(out);
                    return Input::Eof;
                }
                delete_forward(&mut buf, pos);
                continue;
            }
            match b {
                // Enter. Both spellings, since a terminal in raw mode may send
                // either depending on ICRNL.
                b'\r' | b'\n' => {
                    view.end(out, prompt, &buf, "");
                    view.flush(out);
                    return Input::Line(buf);
                }
                // Ctrl-A / Ctrl-E.
                0x01 => pos = 0,
                0x05 => pos = buf.len(),
                // Ctrl-B / Ctrl-F.
                0x02 => pos = step_back(&buf, pos),
                0x06 => pos = step_forward(&buf, pos),
                // Ctrl-K / Ctrl-U: kill to end / to start. What they take goes
                // to the kill buffer for Ctrl-Y, which is the difference
                // between a mistyped line being lost and being moved. The
                // `get` is the lint's form of the slice beside it and NOT a
                // handled case: the `truncate`/`drain` on the next line rests
                // on the same index, so both hold or neither does.
                0x0b => {
                    last_kill = self.kill_text(buf.get(pos..).unwrap_or_default(), false, was_kill);
                    buf.truncate(pos);
                }
                0x15 => {
                    last_kill = self.kill_text(buf.get(..pos).unwrap_or_default(), true, was_kill);
                    buf.drain(..pos);
                    pos = 0;
                }
                // Ctrl-W: kill the word before the cursor.
                0x17 => {
                    let start = word_start(&buf, pos);
                    last_kill =
                        self.kill_text(buf.get(start..pos).unwrap_or_default(), true, was_kill);
                    buf.drain(start..pos);
                    pos = start;
                }
                // Ctrl-Y: put the kill buffer back at the cursor, which then
                // sits AFTER it -- so a second Ctrl-Y inserts a second copy
                // rather than overwriting the first. `pos` is a boundary and
                // the buffer holds whole characters, so the insert cannot
                // split one and the byte count lands on a boundary too.
                0x19 => {
                    buf.insert_str(pos, &self.kill);
                    pos = pos.saturating_add(self.kill.len());
                }
                // Ctrl-L: clear the screen and redraw on the top line.
                0x0c => {
                    view.painter.forget();
                    view.say(out, "\x1b[H\x1b[2J");
                }
                // Ctrl-R: reverse incremental search. The key that ENDED it
                // comes back to be dispatched here, which is what makes Enter
                // run what was found and Ctrl-A go to its start.
                0x12 => {
                    pending = self.reverse_search(
                        keys,
                        out,
                        &mut view,
                        &mut buf,
                        &mut pos,
                        &mut browse,
                        &mut draft,
                    );
                    if pending.is_none() {
                        view.end(out, prompt, &buf, "\n");
                        view.flush(out);
                        return Input::Eof;
                    }
                    continue;
                }
                // Ctrl-P / Ctrl-N, and the arrows below arrive here too.
                0x10 => self.browse(-1, &mut browse, &mut buf, &mut pos, &mut draft),
                0x0e => self.browse(1, &mut browse, &mut buf, &mut pos, &mut draft),
                // Backspace, both spellings.
                0x7f | 0x08 => {
                    let start = step_back(&buf, pos);
                    buf.drain(start..pos);
                    pos = start;
                }
                0x1b => match escape(&mut *keys.next) {
                    Escape::Key(Key::Up) => {
                        self.browse(-1, &mut browse, &mut buf, &mut pos, &mut draft)
                    }
                    Escape::Key(Key::Down) => {
                        self.browse(1, &mut browse, &mut buf, &mut pos, &mut draft)
                    }
                    Escape::Key(Key::Left) => pos = step_back(&buf, pos),
                    Escape::Key(Key::Right) => pos = step_forward(&buf, pos),
                    Escape::Key(Key::Home) => pos = 0,
                    Escape::Key(Key::End) => pos = buf.len(),
                    Escape::Key(Key::Delete) => delete_forward(&mut buf, pos),
                    // The META prefix: a terminal sends Alt-<key> as ESC and
                    // then the key, so this is where readline's word bindings
                    // live. Both cases, because readline answers to either.
                    Escape::Literal(b'b' | b'B') => pos = word_back(&buf, pos),
                    Escape::Literal(b'f' | b'F') => pos = word_forward(&buf, pos),
                    Escape::Literal(b'd' | b'D') => {
                        let end = word_forward(&buf, pos);
                        last_kill =
                            self.kill_text(buf.get(pos..end).unwrap_or_default(), false, was_kill);
                        buf.drain(pos..end);
                    }
                    // Alt-Backspace, whichever byte the terminal sends for it.
                    // Both had a meaning here before: a one-character delete.
                    Escape::Literal(0x7f | 0x08) => {
                        let start = word_back(&buf, pos);
                        last_kill =
                            self.kill_text(buf.get(start..pos).unwrap_or_default(), true, was_kill);
                        buf.drain(start..pos);
                        pos = start;
                    }
                    // Not a binding: the byte comes back as an ordinary key,
                    // which is what makes ESC then Enter submit the line.
                    Escape::Literal(b) => pending = Some(b),
                    Escape::Paste => {
                        let Some(bytes) = pasted_bytes(&mut *keys.next, src.admission) else {
                            view.end(out, prompt, &buf, "\n");
                            view.flush(out);
                            return Input::Eof;
                        };
                        let (before, after) = buf.split_at_checked(pos).unwrap_or((&buf, ""));
                        let taken = bytes.and_then(|bytes| {
                            Ok(Paste {
                                text: pasted_text(before, &bytes, after, src.admission)?,
                                at: 0,
                                after: after.len(),
                            })
                        });
                        match taken.and_then(|mut paste| {
                            let line = paste.line(src.admission)?;
                            self.paste = paste;
                            Ok(line)
                        }) {
                            Ok(Some(line)) => {
                                view.show(prompt, &line, line.len());
                                view.end(out, prompt, &line, "");
                                view.flush(out);
                                return Input::Line(line);
                            }
                            // One line, which the next turn puts in place.
                            Ok(None) => {}
                            Err(why) => view.refuse(out, prompt, &buf, why),
                        }
                        continue;
                    }
                    Escape::Unknown => {}
                },
                // Tab completes the word under the cursor, and a SECOND Tab
                // lists what it could not choose between -- ash's `lastWasTab`.
                // With nothing to complete the byte is TYPED instead: `<<-EOF`
                // is a here-doc form whose whole point is the leading tab, so a
                // prompt that cannot enter one cannot enter that script.
                b'\t' => match complete::complete(&buf, pos, src) {
                    // Leave the line untouched when a completion cannot be built.
                    Err(_) => {}
                    Ok(None) => {
                        if crate::allocation::reserve_string_in(src.admission, &mut buf, 1).is_err()
                        {
                            continue;
                        }
                        buf.insert(pos, '\t');
                        pos += 1;
                    }
                    Ok(Some(c)) => {
                        // A UNIQUE match finished the word, so the next Tab is
                        // not a double-tab -- busybox clears `lastWasTab` in
                        // exactly that branch (lineedit.c:1329). Without this,
                        // a Tab after `pw<Tab>` sees an empty word past a
                        // command and dumps the whole directory.
                        last_tab = c.matches.len() > 1;
                        // Boundary-safe: `start` comes from `char_indices` and
                        // `end` is `pos`, which the invariant above keeps on a
                        // boundary.
                        if Some(c.insert.as_str()) != buf.get(c.start..c.end) {
                            let extra =
                                c.insert.len().saturating_sub(c.end.saturating_sub(c.start));
                            if crate::allocation::reserve_string_in(src.admission, &mut buf, extra)
                                .is_err()
                            {
                                last_tab = false;
                                continue;
                            }
                            buf.replace_range(c.start..c.end, &c.insert);
                            pos = c.start.saturating_add(c.insert.len());
                        } else if was_tab {
                            let columns = view.terminal.columns();
                            if let Ok(list) = complete::listing(src.admission, &c.matches, columns)
                            {
                                view.end(out, prompt, &buf, "\n");
                                view.say(out, &list);
                            }
                            // The listing is on the screen, so the Tab AFTER
                            // it does nothing and the one after that lists
                            // again -- busybox's same alternation, which beeps
                            // where this is silent.
                            last_tab = false;
                        }
                    }
                },
                // Any other control byte is ignored rather than inserted: a
                // literal 0x00 or 0x1a in the line would reach the parser as
                // something no script can contain.
                0x00..=0x1f => {}
                _ => {
                    // `insert` is boundary-safe by invariant: `pos` only ever
                    // comes from 0, `buf.len()`, or the two boundary walkers.
                    let (typed, back) = character(&mut *keys.next, b);
                    if let Some(c) = typed {
                        buf.insert(pos, c);
                        pos += c.len_utf8();
                    }
                    pending = back;
                }
            }
        }
    }

    /// Ctrl-R: readline's reverse incremental search, which busybox mimics
    /// (`reverse_i_search`, lineedit.c:2325). The prompt becomes
    /// `(reverse-i-search)'…': `, every printable key narrows the pattern, and
    /// Ctrl-R again steps to the next OLDER match. The cursor lands on the
    /// match inside the line rather than at either end of it.
    ///
    /// Returns the byte that ENDED the search, for the caller to dispatch as
    /// an ordinary key — busybox's `goto again`, and the whole ergonomics of
    /// the thing: Enter runs what was found, Ctrl-A goes to its start, Ctrl-C
    /// abandons it, and none of that is written here. `None` is end of input.
    #[allow(clippy::too_many_arguments)]
    fn reverse_search<W: Write>(
        &self,
        keys: &mut Keys<'_>,
        out: &mut W,
        view: &mut View<'_>,
        buf: &mut String,
        pos: &mut usize,
        browse: &mut usize,
        draft: &mut String,
    ) -> Option<u8> {
        let mut pattern = String::new();
        let mut pending: Option<u8> = None;
        loop {
            view.show(&format!("(reverse-i-search)'{pattern}': "), buf, *pos);
            if pending.is_none() {
                view.flush(out);
            }
            let b = pending.take().or_else(&mut *keys.next)?;
            view.measure((keys.size)());
            // What the pattern goes back to if this key finds nothing. A
            // shortening key leaves it already shorter, and truncating to a
            // length past the end does nothing, so one line covers both.
            let restore = pattern.len();
            let mut older = false;
            // The two bytes the DRIVER owns are the caller's here too. With
            // `ISIG` cleared the EDITOR is what implements them, so a search
            // that took them as pattern text would be a hole in that
            // emulation exactly where the operator had moved the key --
            // `stty intr x`, and Ctrl-R makes `x` unable to interrupt.
            if Some(b) == keys.intr || Some(b) == keys.eof {
                return Some(b);
            }
            match b {
                // Backspace, both spellings: a CHARACTER off the pattern.
                0x7f | 0x08 => {
                    pattern.pop();
                }
                0x12 => older = true,
                // Every other control byte ends the search and belongs to the
                // caller, which puts the real prompt back before it obeys it.
                0x00..=0x1f => return Some(b),
                _ => {
                    let (typed, back) = character(&mut *keys.next, b);
                    if let Some(c) = typed {
                        pattern.push(c);
                    }
                    pending = back;
                }
            }
            // From where the operator already is, INCLUSIVE — except after a
            // Ctrl-R, which starts one older. That exception is what makes
            // repeated Ctrl-R walk back through the matches instead of
            // finding the same one every time.
            let from = match older {
                true => browse.checked_sub(1),
                false => Some(*browse),
            };
            match from.and_then(|f| crate::line_edit::search_back(&self.history, &pattern, f)) {
                Some((h, at)) => {
                    // Park the draft before leaving it, exactly as `browse`
                    // does, or arrowing back down to it restores a stale one.
                    if *browse == self.history.len() {
                        draft.clone_from(buf);
                    }
                    if let Some(line) = self.history.get(h) {
                        buf.clone_from(line);
                    }
                    *browse = h;
                    *pos = at;
                }
                None => {
                    // The key that found nothing is TAKEN BACK, so what is on
                    // screen always matches something. Silence would leave the
                    // operator unable to tell a rejected key from an ignored
                    // one, which is what the bell is for.
                    pattern.truncate(restore);
                    view.say(out, "\x07");
                }
            }
        }
    }

    /// Step `delta` through the history, parking the line being typed at the
    /// far end so browsing away and back does not lose it.
    fn browse(
        &self,
        delta: isize,
        browse: &mut usize,
        buf: &mut String,
        pos: &mut usize,
        draft: &mut String,
    ) {
        let len = self.history.len();
        let Some(next) = crate::line_edit::history_step(len, *browse, delta) else {
            return;
        };
        if *browse == len {
            *draft = buf.clone();
        }
        *browse = next;
        *buf = match self.history.get(next) {
            Some(line) => line.clone(),
            None => draft.clone(),
        };
        *pos = buf.len();
    }
}

/// What a history file held.
struct Loaded {
    /// The last `max` non-empty lines.
    kept: Vec<String>,
    /// How many non-empty lines there were altogether, which is what the trim
    /// threshold is measured against.
    total: usize,
    /// Whether the last byte is a newline, an empty file counting as yes. A
    /// file cut off mid-line would otherwise have the next append GLUE the new
    /// command onto the fragment, and `betagamma` is a history entry naming a
    /// command nobody typed.
    terminated: bool,
    /// Whether the file has more in front of what was read.
    clipped: bool,
}

impl Loaded {
    /// Whether lines that were to be kept are in the part that was not read.
    fn partial(&self, max: usize) -> bool {
        self.clipped && self.total < max
    }

    /// What the trim threshold is measured against. The lines in front of the
    /// window are not counted, so a file with enough inside it is due: counting
    /// from the window alone, it would grow with every session.
    fn lines(&self, max: usize) -> usize {
        match self.clipped && !self.partial(max) {
            true => usize::MAX,
            false => self.total,
        }
    }
}

/// Read the file, or `None` if it cannot be read — which is NOT the same as an
/// absent one, and the difference is the whole of a trim's safety: a trim that
/// read nothing would otherwise write nothing over a history that is merely
/// unreadable this instant.
///
/// Lossy rather than refusing a file that is not UTF-8, which is the rule the
/// rest of this shell already applies to input it did not write: a history
/// carrying one undecodable byte should not cost the operator every other line
/// in it. Empty lines are dropped, as busybox drops them on load.
fn read_history(path: &Path, max: usize, window: u64) -> Option<Loaded> {
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        // Absent is an empty history, which is what a first session has.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Some(Loaded {
                kept: Vec::new(),
                total: 0,
                terminated: true,
                clipped: false,
            });
        }
        Err(_) => return None,
    };
    // `HISTFILE` is a variable, so the file behind it need not be a history:
    // a device has no end to read to, and a trim would put a file in its place.
    let meta = f.metadata().ok().filter(|m| m.is_file())?;
    // From the END, since the end is what is kept.
    let clipped = meta.len() > window;
    if clipped {
        f.seek(std::io::SeekFrom::Start(meta.len().saturating_sub(window)))
            .ok()?;
    }
    let mut bytes = Vec::new();
    if f.take(window).read_to_end(&mut bytes).is_err() {
        return None;
    }
    let terminated = bytes.last().is_none_or(|b| *b == b'\n');
    // The window opened mid-file, so its first line is whatever was left of
    // the line the cut landed in -- half a command, which is not one.
    let whole = match clipped {
        true => bytes
            .iter()
            .position(|b| *b == b'\n')
            .and_then(|at| bytes.get(at..))
            .unwrap_or_default(),
        false => &bytes,
    };
    // COUNTED first and collected second, so only the lines actually kept are
    // allocated and none of them is ever moved.
    let lines = || {
        whole
            .split(|b| *b == b'\n')
            .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
            .filter(|l| !l.is_empty())
    };
    let total = lines().count();
    let kept = lines()
        .skip(total.saturating_sub(max))
        .map(|l| String::from_utf8_lossy(l).into_owned())
        .collect();
    Some(Loaded {
        kept,
        total,
        terminated,
        clipped,
    })
}

/// Rewrite the file with only the lines that are kept, and answer how many
/// that was. `None` if nothing was rewritten, which leaves the caller's count
/// alone and so retries on the next command rather than never again.
///
/// Through a temporary and a `rename`, so a concurrent reader sees the old file
/// or the new one and never a half-written one. The temporary carries this
/// process's pid, as busybox's does, so two shells trimming at the same moment
/// do not write the same path. Unlike busybox, a failed rename takes the
/// temporary with it rather than leaving it beside the history for good.
fn rewrite_history(path: &Path, max: usize, window: u64) -> Option<usize> {
    // Re-READ rather than writing this session's own memory out: another shell
    // may have appended lines this one has never seen, and they are history
    // too. It is the same read busybox does before its rewrite.
    //
    // A file that cannot be READ is not one to rewrite. Without this a
    // transient EACCES makes the read answer "empty" and the rewrite put that
    // over the history -- a trim that erases it, and reports success.
    let loaded = read_history(path, max, window)?;
    // The lines before the window are still to be kept, so nothing is dropped.
    if loaded.partial(max) {
        return Some(loaded.total);
    }
    let mut body = String::new();
    for line in &loaded.kept {
        body.push_str(line);
        body.push('\n');
    }
    // Over what the path RESOLVES to. Appends follow a symlinked `HISTFILE`
    // to its target; renaming over the link itself would replace the link
    // with a regular file, and every later append would go there instead --
    // the target silently stopping at the last line before the first trim.
    // Putting the temporary beside the target is also what keeps the rename
    // within one filesystem.
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut name = target.as_os_str().to_os_string();
    name.push(format!(".{}.new", std::process::id()));
    let tmp = PathBuf::from(name);
    // `create_new`, so the open FAILS rather than following something already
    // at that name. The path is predictable -- a directory and a pid -- so
    // anyone who can write to the history's directory could leave a symlink
    // there, and `create(true).truncate(true)` would follow it and write the
    // operator's history over whatever it points at. Nothing is removed on
    // this arm: the file that is there is not ours.
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp);
    let Ok(mut f) = opened else {
        return None;
    };
    // Flushed to the DEVICE before the rename rather than only to the kernel.
    // The rename is atomic for the NAME and says nothing about the data behind
    // it, so a crash just after can leave the history naming blocks that were
    // never written -- an empty file where the whole history was. busybox's
    // `fclose` does not do this either, and this is the one place the cost is
    // affordable: a trim happens once in thousands of commands.
    // The trim puts a NEW inode in place of the old one, so without this every
    // trim would silently reset whatever mode the operator had set on their
    // history to this function's idea of one. 0600 is the fallback and not the
    // answer: the file that is there already has the mode it should keep.
    if let Ok(m) = std::fs::metadata(&target) {
        let _ = f.set_permissions(m.permissions());
    }
    if f.write_all(body.as_bytes()).is_err() || f.sync_data().is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    drop(f);
    if std::fs::rename(&tmp, &target).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(loaded.kept.len())
}

/// `$HISTFILE`, or `$HOME/.ash_history` written back into the variable.
///
/// An EMPTY `HISTFILE` names no file and is not defaulted, which is how ash
/// behaves for a different reason: it only defaults an UNSET one, then hands
/// the empty string to `fopen`, which fails. Same outcome, without the failed
/// open.
/// A RELATIVE one is resolved against the shell's directory rather than the
/// process's, for the reason completion resolves its own: `cd` moves `sh.cwd`
/// and never `chdir`s, and a profile that cd's runs BEFORE this. The variable
/// keeps what was written into it; only the file this session opens is
/// absolute.
fn history_path(sh: &mut Shell) -> Option<PathBuf> {
    if let Some(f) = sh.get_var("HISTFILE") {
        return (!f.is_empty()).then(|| sh.resolve(&f));
    }
    // An empty `HOME` names no history either, where busybox would join it to
    // nothing and write `/.ash_history` — a file in the root of the
    // filesystem, from a variable nobody set.
    let home = sh.get_var("HOME").filter(|h| !h.is_empty())?;
    let path = Path::new(&home).join(".ash_history");
    // Only when the assignment can SUCCEED. A readonly `HISTFILE` refusing one
    // is a diagnostic on stderr before the first prompt, about a default the
    // operator never asked for, and the history it names is used either way.
    if !sh.vars.get("HISTFILE").is_some_and(|v| v.readonly) {
        let _ = sh.set_var("HISTFILE", &path.to_string_lossy());
    }
    Some(sh.resolve(&path.to_string_lossy()))
}

fn history_size(sh: &Shell) -> NonZeroUsize {
    crate::line_edit::history_limit(sh.get_var("HISTFILESIZE").as_deref(), DEFAULT_MAX)
}

/// What `edit` needs of the terminal, gathered rather than reached for.
///
/// The key dispatch is where the "`pos` is always on a character boundary"
/// invariant lives, and a violation of it is an immediate panic inside
/// `String::insert`. A test that cannot press a key cannot check that, so the
/// terminal arrives as four fields instead of as three descriptors.
struct Keys<'a> {
    next: &'a mut dyn FnMut() -> Option<u8>,
    /// Columns, and rows when they are known. `None` when the size cannot be
    /// read, so the caller keeps the last one it knew.
    size: &'a mut dyn FnMut() -> Option<(u16, Option<u16>)>,
    /// `None` when the terminal has the character DISABLED. Linux spells that
    /// `_POSIX_VDISABLE`, which is a zero byte -- and a zero taken as an ordinary
    /// binding would make NUL abandon the line or end the session.
    intr: Option<u8>,
    eof: Option<u8>,
}

fn next_byte(src: &mut std::fs::File) -> Option<u8> {
    let mut one = [0u8; 1];
    loop {
        return match src.read(&mut one) {
            Ok(1) => one.first().copied(),
            // EINTR is not end of input: every `None` here ends the SESSION, and
            // a signal that arrives while the operator is between keystrokes is
            // not them closing the terminal. Bounded by the read itself, which
            // blocks until a key or a real error.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            _ => None,
        };
    }
}

/// The bytes of a paste, up to its end mark, or why it is not taken. `None` is
/// end of input. A refused paste is still read to its end, or the rest of it
/// would be typed into the line and run.
fn pasted_bytes(
    next: &mut dyn FnMut() -> Option<u8>,
    admission: &dyn crate::allocation::Reservations,
) -> Option<Result<Vec<u8>, &'static str>> {
    let mut taken = Ok(Vec::new());
    let mut matched = 0usize;
    while matched < PASTE_END.len() {
        let b = next()?;
        // ESC appears only at the start of the mark, so a mismatch can restart
        // it nowhere else.
        matched = match PASTE_END.get(matched) == Some(&b) {
            true => matched.saturating_add(1),
            false => usize::from(PASTE_END.first() == Some(&b)),
        };
        if let Ok(bytes) = &mut taken {
            if bytes.len() >= PASTE_MAX.saturating_add(PASTE_END.len()) {
                taken = Err("td-sh: paste too long, none of it was taken");
            } else if crate::allocation::push_in(admission, bytes, b).is_err() {
                taken = Err(PASTE_REFUSED);
            }
        }
    }
    if let Ok(bytes) = &mut taken {
        bytes.truncate(bytes.len().saturating_sub(PASTE_END.len()));
    }
    Some(taken)
}

const PASTE_REFUSED: &str = "td-sh: no memory for the paste, none of it was taken";
const PASTE_DROPPED: &str = "td-sh: no memory for the rest of the paste, it was dropped";

/// The line around the cursor with `bytes` pasted into it. Every spelling of a
/// line end becomes `\n`. Tab is text here rather than a request to complete, and
/// the other control characters are dropped, as they are when typed.
fn pasted_text(
    before: &str,
    bytes: &[u8],
    after: &str,
    admission: &dyn crate::allocation::Reservations,
) -> Result<String, &'static str> {
    let size = before
        .len()
        .saturating_add(bytes.len())
        .saturating_add(after.len());
    let mut text = String::new();
    crate::allocation::reserve_string_in(admission, &mut text, size).map_err(|_| PASTE_REFUSED)?;
    let mut add = |piece: &str| {
        crate::allocation::push_str_in(admission, &mut text, piece).map_err(|_| PASTE_REFUSED)
    };
    add(before)?;
    let mut returned = false;
    for c in bytes.utf8_chunks().flat_map(|chunk| chunk.valid().chars()) {
        let was_return = std::mem::replace(&mut returned, c == '\r');
        let c = match c {
            '\n' if was_return => continue,
            '\r' => '\n',
            '\n' | '\t' => c,
            c if c.is_control() => continue,
            c => c,
        };
        add(c.encode_utf8(&mut [0; 4]))?;
    }
    add(after)?;
    Ok(text)
}

fn delete_forward(buf: &mut String, pos: usize) {
    buf.drain(pos..step_forward(buf, pos));
}

/// The line on the terminal, and what is still to be written there.
struct View<'a> {
    painter: Painter,
    terminal: Terminal,
    admission: &'a dyn crate::allocation::Reservations,
}

impl<'a> View<'a> {
    fn new(terminal: Terminal, admission: &'a dyn crate::allocation::Reservations) -> Self {
        Self {
            painter: Painter::default(),
            terminal,
            admission,
        }
    }

    /// The last size known stands when the terminal will not say.
    fn measure(&mut self, size: Option<(u16, Option<u16>)>) {
        if let Some((width, height)) = size {
            self.terminal.width = Some(width);
            self.terminal.height = height;
        }
    }

    /// Leave what a command wrote last, line end or not, above the prompt.
    fn start(&mut self) {
        self.painter.fresh_row(self.admission, self.terminal);
    }

    fn show(&mut self, prompt: &str, text: &str, pos: usize) {
        self.painter
            .paint(self.admission, self.terminal, prompt, text, pos);
    }

    /// Put `after` below the line, or right after it when it does not start
    /// with a line end. The next line drawn starts a prompt of its own.
    fn end<W: Write>(&mut self, out: &mut W, prompt: &str, text: &str, after: &str) {
        let done = after.is_empty() || after.starts_with('\n');
        self.painter
            .finish(self.admission, self.terminal, prompt, text, done);
        self.say(out, after);
    }

    /// Say why a paste was not taken.
    fn refuse<W: Write>(&mut self, out: &mut W, prompt: &str, text: &str, why: &str) {
        self.end(out, prompt, text, "\n");
        self.say(out, why);
        self.say(out, "\n");
    }

    /// `text` at the cursor, in a write of its own when there is no memory to
    /// add it to the next one.
    fn say<W: Write>(&mut self, out: &mut W, text: &str) {
        if !self.painter.say(self.admission, text) {
            self.flush(out);
            let _ = out.write_all(text.as_bytes());
        }
    }

    /// One write, not a write per piece: a File is unbuffered, and a redraw
    /// that reached the terminal in fragments would be visible as one.
    fn flush<W: Write>(&mut self, out: &mut W) {
        self.painter.flush(|frame| {
            let _ = out.write_all(frame.as_bytes());
        });
    }
}

/// The effective uid, out of `/proc/self/status` rather than `getuid(2)`.
///
/// `\$` is the only escape that needs it, and reading it is what keeps this
/// off td-sh's syscall surface — the roster in UNSAFE.md, td-sh stays at four.
/// The EFFECTIVE uid is the second field, which is the one that decides
/// whether the shell can write where root can.
fn effective_uid() -> Option<u32> {
    effective_uid_in(&std::fs::read_to_string("/proc/self/status").ok()?)
}

/// The login name for `uid`, out of `/etc/passwd`.
///
/// By uid rather than by `$USER`, because `$USER` is inherited and survives an
/// `su`: a prompt that still said the old name after switching user would be
/// the one thing this escape exists to prevent. `$USER` is the fallback for an
/// image with no passwd file, not the first answer.
fn passwd_name(passwd: &str, uid: u32) -> Option<&str> {
    for line in passwd.lines() {
        let mut fields = line.split(':');
        // `continue`, not `?`: a malformed line skips itself rather than
        // abandoning the rest of the file.
        let Some(name) = fields.next() else { continue };
        let _password = fields.next();
        if fields.next().and_then(|u| u.parse::<u32>().ok()) == Some(uid) {
            return Some(name);
        }
    }
    None
}

fn labels(sh: &Shell) -> Context<'_> {
    Context {
        ssh: context::via_ssh(|key| sh.var_text(key)),
        mux: sh.var_text("TD_MUX"),
        sandbox: sh.var_text("TD_SANDBOX"),
    }
}

/// Choose a default once the profiles have had their say on PS1, TERM and NO_COLOR.
pub fn seed_prompt(sh: &mut Shell, repl: bool, login: bool) {
    if sh.var_text("PS1").is_some() {
        return;
    }
    let mut storage = [0; context::PROMPT_BYTES];
    let mut raw = if login { r"\u@\h:\w\$ " } else { r"\w \$ " };
    if repl
        && std::io::stdin().is_terminal()
        && (std::io::stdout().is_terminal() || std::io::stderr().is_terminal())
    {
        let td = sh.var_text("TERM") == Some("td-term");
        let context = labels(sh).checked();
        if td || context.sandbox.is_some() || context.mux.is_some() || context.ssh {
            let color = td && sh.var_text("NO_COLOR").is_none_or(str::is_empty);
            raw = crate::allocation::format_into(
                &mut storage,
                format_args!("{}", context.prompt(color)),
            )
            .unwrap_or(r"\u@\H \w\$ ");
        }
    }
    // An unset inherited PS1 keeps its export attribute. This default
    // describes our own terminal, even when a profile uses `set -a`.
    if sh.set_var("PS1", raw).is_ok() {
        sh.unexport("PS1");
    }
}

/// Only the editor's real terminal can receive a title or a prompt mark.
pub fn show_activity(sh: &Shell, activity: &str) -> bool {
    if sh.var_text("TERM") != Some("td-term") || !std::io::stdin().is_terminal() {
        return false;
    }
    let Some(mut out) = sink() else {
        return false;
    };
    let mut storage = [0; 65];
    let host = context::hostname(&mut storage);
    let (tilde, cwd) =
        crate::line_edit::prompt_path(sh.logical_cwd.to_str().unwrap_or("?"), sh.var_text("HOME"));
    let title = Title::new(format_args!(
        "{host}{} · {activity} · {tilde}{cwd}",
        labels(sh)
    ));
    out.write_all(title.sequence().as_bytes()).is_ok()
}

/// What the SHELL knows that a prompt escape may ask about.
///
/// Passed in rather than read here, because the two that matter are not facts
/// about the process. `cd` moves the shell's own `logical_cwd` and never
/// chdirs the process, so `std::env::current_dir()` answers where the shell
/// STARTED for the rest of its life; and `$USER` may have been assigned in the
/// shell without reaching the environment.
pub struct PromptEnv<'a> {
    pub home: Option<&'a str>,
    pub user: Option<&'a str>,
    pub cwd: &'a std::path::Path,
}

/// Expand PS1 or PS2. Put the marker in the editor's redraw so a fresh
/// row or a resize cannot erase it. Only a primary prompt starts a command.
pub fn expand_prompt(
    admission: &dyn crate::allocation::Reservations,
    raw: &str,
    env: &PromptEnv<'_>,
    mark: bool,
) -> Result<String, crate::allocation::FormatError> {
    struct Prompt<'a> {
        raw: &'a str,
        facts: PromptFacts<'a>,
        mark: bool,
    }
    impl std::fmt::Display for Prompt<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            if self.mark {
                f.write_str("\x1b]133;A\x07")?;
            }
            render_prompt(f, self.raw, &self.facts)
        }
    }

    // Avoid scanning /etc/passwd for a prompt that doesn't ask for a user.
    let (mut user, mut host, mut root) = (false, false, false);
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            continue;
        }
        match chars.next() {
            Some('u') => user = true,
            Some('h' | 'H') => host = true,
            Some('$') => root = true,
            _ => {}
        }
    }
    let uid = if user || root { effective_uid() } else { None };
    let passwd = if user {
        std::fs::read_to_string("/etc/passwd").ok()
    } else {
        None
    };
    let mut storage = [0; 65];
    let lossy;
    let cwd = if let Some(path) = env.cwd.to_str() {
        path
    } else {
        lossy = crate::allocation::format_in(admission, format_args!("{}", env.cwd.display()))?;
        &lossy
    };
    let facts = PromptFacts {
        user: uid
            .and_then(|id| passwd_name(passwd.as_deref()?, id))
            .or(env.user),
        host: host.then(|| context::hostname(&mut storage)),
        cwd: Some(cwd),
        home: env.home,
        root: uid == Some(0),
    };
    let prompt = Prompt { raw, facts, mark };
    crate::allocation::format_in(admission, format_args!("{prompt}"))
}

/// The descriptor the editor DRAWS on, which is not necessarily stdout.
///
/// An interactive shell whose stdout is redirected — `td-sh -i > log` — still
/// has to show the operator the line they are editing, and must not pour redraw
/// escapes into the file; readline does the same, defaulting its output to
/// stderr. Falling back to no terminal at all (both redirected) means no raw
/// mode, which is the honest answer: there is nowhere to draw.
///
/// A DUP rather than a borrow, so every write goes through one unbuffered handle
/// whose close is the editor's own and cannot take the shell's stdout with it.
fn sink() -> Option<std::fs::File> {
    pick_sink([std::io::stdout().as_fd(), std::io::stderr().as_fd()])
}

/// Split from `sink` so the half that matters is testable without a terminal:
/// that nothing which is NOT one is ever chosen. The other half — that a
/// terminal IS chosen, stdout before stderr — needs a terminal to assert, and
/// making one in-process needs `TIOCSPTLCK`, a request outside this crate's
/// roster. It is checked by driving the built shell through a pty instead.
fn pick_sink(candidates: [std::os::fd::BorrowedFd<'_>; 2]) -> Option<std::fs::File> {
    for fd in candidates {
        if fd.is_terminal() {
            // `continue`, not `return`: a dup that failed (EMFILE) says nothing
            // about the next candidate.
            if let Ok(dup) = fd.try_clone_to_owned() {
                return Some(std::fs::File::from(dup));
            }
        }
    }
    None
}

/// The kernel's own line discipline, for a stdin that is not an editable
/// terminal — a pipe, a file, or a console that would not take `TCSETS`.
///
/// Through the same unbuffered handle the `read` builtin takes, and never past
/// the line: `std::io::Stdin` is a `BufReader`, so reading a line through it
/// pulls up to 8 KiB off a descriptor the SCRIPT shares with the commands in
/// it. `printf 'read v\nDATA\n' | td-sh -i` left `read` at end of input with
/// the line it wanted sitting in the shell's own buffer, where bash hands it
/// over. Sharing the handle rather than taking a second one is what keeps the
/// two from disagreeing about position.
///
/// This defers to `read_script_line`, so which of the two readers runs follows
/// from the descriptor rather than from being interactive: `td-sh -i < file`
/// takes the block-and-rewind path, and `-i` on a pipe or on a console that
/// refused raw mode takes the byte-at-a-time one. A non-interactive stdin
/// script never reaches here at all — `main`'s parser pulls from
/// `read_script_line` directly.
fn read_cooked(prompt: &str, interruptible: bool) -> Input {
    let who = if interruptible {
        Interrupts::listening()
    } else {
        Interrupts::Fatal
    };
    // stderr, as POSIX requires of PS1/PS2 and as ash writes it (`out2`,
    // ash.c:2712): this path is reached with no terminal to draw on, where a
    // prompt on stdout is data in whatever the operator redirected it to.
    // Flushed although `Stderr` is unbuffered: a prompt that never appears is
    // not something the tests could see, since they read the stream at exit.
    let mut err = std::io::stderr();
    let _ = write!(err, "{prompt}");
    let _ = err.flush();
    match read_script_line(who) {
        ScriptLine::Interrupted => {
            let _ = writeln!(err);
            Input::Interrupted
        }
        // The terminator is not part of what the operator typed, and a console
        // may end a line CRLF. Stripped HERE rather than in the reader, because
        // in a SCRIPT those same bytes are the script's own: whether the last
        // line ended in a newline decides whether a trailing `\` is a line
        // continuation, and a carriage return inside a quoted value is data.
        ScriptLine::Line(mut line) => {
            while line.ends_with('\n') || line.ends_with('\r') {
                line.pop();
            }
            Input::Line(line)
        }
        // A failed read ends the prompt loop, which is what `read_line` did.
        ScriptLine::Eof | ScriptLine::Failed(_) => Input::Eof,
    }
}

/// What one raw line off stdin turned out to be.
pub enum ScriptLine {
    /// The bytes up to and INCLUDING the newline — or without one, at the end
    /// of input. Verbatim: a script's own bytes are not this reader's to
    /// normalise.
    Line(String),
    Eof,
    /// Reported rather than folded into `Eof`, because a script that stopped
    /// because its input FAILED is not a script that ended.
    Failed(String),
    /// The caller answers interrupts, and one came first. What had been read of
    /// the line is dropped with it.
    Interrupted,
}

/// Bytes taken per read once stdin is known to be seekable. Big enough that an
/// ordinary line costs one read, small enough that the rewind after it is short.
const SCRIPT_BLOCK: usize = 256;

/// Whether stdin can be rewound, asked once. The handle is a dup taken at first
/// use, so nothing the script does to fd 0 afterwards changes the answer.
static STDIN_REWINDABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// One line off stdin, never leaving the descriptor past the newline.
///
/// Through the same handle the `read` builtin takes, `process::stdin_raw`:
/// `std::io::Stdin` is a `BufReader`, so reading a line through it pulls up to
/// 8 KiB off a descriptor the script SHARES with the commands in it. Sharing
/// the handle rather than opening a second one is the point — two dups would
/// have one offset but two buffers, which is the bug this exists to avoid.
///
/// How the line is taken depends on whether that descriptor can be given back
/// to. A SEEKABLE stdin is read a block at a time and rewound to the byte after
/// the newline, which is what bash does; an UNSEEKABLE one — pipe, FIFO,
/// terminal — has no way to return an over-read, so it goes a byte at a time.
/// Either way the descriptor ends up exactly past the line, which is what makes
/// `cat` in `sh < script` see the lines the parser did not take.
///
/// A script given as a FILE OPERAND is still read whole (`Start::Script`);
/// everything else reaching stdin comes through here, `sh < script` included.
pub fn read_script_line(who: Interrupts) -> ScriptLine {
    let handle = match crate::process::stdin_raw() {
        Ok(handle) => handle,
        Err(e) => return ScriptLine::Failed(crate::exec::strerror(&e)),
    };
    let seekable = *STDIN_REWINDABLE.get_or_init(|| {
        // A REGULAR FILE, and one that answers a position query. Answering is
        // not enough on its own: a descriptor can take `stream_position` and
        // still refuse the negative seek this path ends with, and by then the
        // block has been read and there is nothing to give back. A regular
        // file is the kind whose rewind is guaranteed — and it is what
        // `sh < script` is. Anything else takes the byte-at-a-time loop, which
        // is correct for every descriptor and merely slower.
        let mut probe: &std::fs::File = &handle;
        handle.metadata().is_ok_and(|m| m.file_type().is_file()) && probe.stream_position().is_ok()
    });
    let read = if seekable {
        read_line_block(&handle)
    } else {
        match read_line_bytewise(&handle, who) {
            Ok(None) => return ScriptLine::Interrupted,
            read => read.map(Option::unwrap_or_default),
        }
    };
    let bytes = match read {
        Ok(bytes) => bytes,
        Err(e) => return ScriptLine::Failed(e),
    };
    if bytes.is_empty() {
        return ScriptLine::Eof;
    }
    match String::from_utf8(bytes) {
        Ok(mut line) => {
            crate::exec::drop_nuls(&mut line);
            ScriptLine::Line(line)
        }
        // The message `read_to_string` gave for the same input, which is what
        // this path reported before it read a line at a time.
        Err(_) => ScriptLine::Failed("stream did not contain valid UTF-8".to_string()),
    }
}

/// A line at one syscall per byte: the only way to read a descriptor that cannot
/// be rewound, since anything over-read is taken from the script's own commands.
/// `None` where an interrupt that `who` answers comes before the end of it.
pub(crate) fn read_line_bytewise(
    handle: &std::fs::File,
    who: Interrupts,
) -> Result<Option<Vec<u8>>, String> {
    let mut src: &std::fs::File = handle;
    let mut bytes: Vec<u8> = Vec::new();
    let mut one = [0u8; 1];
    loop {
        if who.before_read(handle.as_raw_fd()).is_err() {
            return Ok(None);
        }
        match src.read(&mut one) {
            // `read_line`, which this replaces, retried an interrupted read;
            // treating it as end of input would truncate a script that has more.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(crate::exec::strerror(&e)),
            Ok(0) => return Ok(Some(bytes)),
            Ok(_) => {
                // Unreachable from a conforming `Read`, and an ERROR rather
                // than the bytes so far: a script line quietly cut short is a
                // different script, where a failure stops it.
                let Some(&byte) = one.first() else {
                    return Err("stdin reported a byte that is not there".to_string());
                };
                bytes.push(byte);
                if byte == b'\n' {
                    return Ok(Some(bytes));
                }
            }
        }
    }
}

/// A line in block reads, rewinding to the byte after the newline.
///
/// The rewind is the whole point rather than tidiness: the parser and the
/// commands it starts share one descriptor, so bytes read past the line would
/// be bytes `cat` in `sh < script` never sees. It is issued before this returns,
/// so the descriptor is ahead only for as long as one read takes — the same
/// window bash's reader has, and it is why this path needs stdin to be seekable
/// rather than merely a regular file.
fn read_line_block(handle: &std::fs::File) -> Result<Vec<u8>, String> {
    let mut src: &std::fs::File = handle;
    let mut bytes: Vec<u8> = Vec::new();
    let mut buf = [0u8; SCRIPT_BLOCK];
    loop {
        let n = match src.read(&mut buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(crate::exec::strerror(&e)),
            // End of input: nothing was over-read, so there is nothing to give
            // back and the descriptor already sits where it should.
            Ok(0) => return Ok(bytes),
            Ok(n) => n,
        };
        // Both of these are unreachable from a conforming `Read` -- `n` is what
        // it just reported reading, and `nl` is an index into that same slice.
        // They fail rather than returning the bytes so far, because a script
        // line quietly cut short is a different script, where an error stops it.
        let Some(chunk) = buf.get(..n) else {
            return Err("stdin reported more bytes than were asked for".to_string());
        };
        let Some(nl) = chunk.iter().position(|&b| b == b'\n') else {
            bytes.extend_from_slice(chunk);
            continue;
        };
        let Some(upto) = chunk.get(..=nl) else {
            return Err("stdin line ended past the bytes it was found in".to_string());
        };
        bytes.extend_from_slice(upto);
        let over = n.saturating_sub(nl.saturating_add(1));
        if over > 0 {
            let back = i64::try_from(over).map_err(|e| e.to_string())?;
            src.seek(std::io::SeekFrom::Current(-back))
                .map_err(|e| crate::exec::strerror(&e))?;
        }
        return Ok(bytes);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::line_draw::model::{Kind, Model, XTERM};
    use crate::line_edit::{next_boundary, prev_boundary};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    fn hist(lines: &[&str]) -> Editor {
        Editor {
            history: lines.iter().map(|s| (*s).to_string()).collect(),
            max: DEFAULT_MAX,
            hist: None,
            kill: String::new(),
            paste: Paste::default(),
            terminal: Terminal::default(),
        }
    }

    /// Cursor motion lands on CHARACTER boundaries, never inside a UTF-8
    /// sequence -- a `String` cannot hold a split one, so getting this wrong is
    /// the difference between an editor and a panic.
    #[test]
    fn the_cursor_moves_by_characters_not_bytes() {
        let s = "aéb漢";
        // a=1, é=2, b=1, 漢=3.
        assert_eq!(next_boundary(s, 0), 1);
        assert_eq!(next_boundary(s, 1), 3);
        assert_eq!(next_boundary(s, 3), 4);
        assert_eq!(next_boundary(s, 4), 7);
        // ... and at the end it stays put rather than running off.
        assert_eq!(next_boundary(s, 7), 7);
        assert_eq!(prev_boundary(s, 7), 4);
        assert_eq!(prev_boundary(s, 4), 3);
        assert_eq!(prev_boundary(s, 3), 1);
        assert_eq!(prev_boundary(s, 1), 0);
        assert_eq!(prev_boundary(s, 0), 0);
    }

    /// Delete-forward at the end is a no-op, and elsewhere takes exactly one
    /// character however many bytes it is.
    #[test]
    fn delete_forward_takes_one_character() {
        let mut s = "aéb".to_string();
        delete_forward(&mut s, 1);
        assert_eq!(s, "ab");
        delete_forward(&mut s, 2);
        assert_eq!(s, "ab", "delete at the end changed the line");
        delete_forward(&mut s, 0);
        assert_eq!(s, "b");
    }

    /// Ctrl-W: trailing blanks THEN the word, so it works from the end of a
    /// line and from the end of a word alike.
    #[test]
    fn ctrl_w_takes_the_word_before_the_cursor() {
        for (line, pos, want) in [
            ("echo one two", 12, 9),
            ("echo one two   ", 15, 9),
            ("echo one two", 8, 5),
            ("   ", 3, 0),
            ("", 0, 0),
            ("one", 3, 0),
            // From mid-word, only the part before the cursor goes.
            ("echo one two", 10, 9),
        ] {
            assert_eq!(word_start(line, pos), want, "{line:?} at {pos}");
        }
    }

    /// Alt-B / Alt-F walk ALPHANUMERIC words, which is not Ctrl-W's rule: the
    /// non-word characters first, then the run of word characters.
    #[test]
    fn the_alt_words_are_alphanumeric_runs() {
        for (line, pos, want) in [
            ("echo foo bar", 0, 4),
            ("echo foo bar", 4, 8),
            // `-` is not alphanumeric, so `foo-bar` is TWO words here where
            // `word_start` sees one.
            ("echo foo-bar", 4, 8),
            ("echo foo", 8, 8),
            ("", 0, 0),
            ("   ", 0, 3),
            ("echo   foo", 4, 10),
            // The leading skip is over NON-WORD characters, not over blanks:
            // starting on punctuation has to cross it, or the walk cannot
            // move at all from here.
            ("echo -bar", 5, 9),
            // `_` is not alphanumeric either, which is where this rule and
            // most editors' idea of a word part company.
            ("echo foo_bar", 4, 8),
            // A CJK character is alphanumeric, so it is word text.
            ("日本 x", 0, 6),
        ] {
            assert_eq!(word_forward(line, pos), want, "forward {line:?} at {pos}");
        }
        for (line, pos, want) in [
            ("echo foo bar", 12, 9),
            ("echo foo bar", 9, 5),
            ("echo foo-bar", 12, 9),
            ("echo foo", 0, 0),
            ("echo foo bar   ", 15, 9),
            ("", 0, 0),
            ("echo f", 6, 5),
            // Ending on punctuation, the mirror of the forward case above.
            ("echo foo-", 9, 5),
            ("echo foo_bar", 12, 9),
            ("echo 日本 x", 12, 5),
        ] {
            assert_eq!(word_back(line, pos), want, "back {line:?} at {pos}");
        }
    }

    /// Where this classifier and readline's PART COMPANY, recorded rather than
    /// left to be discovered. `char::is_alphanumeric` is Alphabetic plus the
    /// three Unicode number categories; glibc's `iswalnum` is a different set
    /// and is not even locale-independent, so exact parity would need category
    /// tables `std` does not expose and a dependency this crate will not take.
    /// Every row was measured against bash 5.2 through a PTY.
    #[test]
    fn the_word_characters_are_rusts_not_readlines() {
        // `A<c>B` walked back from the end: a word character makes the whole
        // run one word, a separator stops the walk at the `B`.
        let one_word = |c: char| {
            let line = format!("A{c}B");
            word_back(&line, line.len()) == 0
        };
        for c in ['a', 'α', '日', '1', 'Ⅷ'] {
            assert!(one_word(c), "{c:?} should be word text");
        }
        for c in ['_', '-', ' ', '/', '.'] {
            assert!(!one_word(c), "{c:?} should not be word text");
        }
        // Rust takes the `No` category and bash does not...
        for c in ['²', '½', '①'] {
            assert!(one_word(c), "{c:?} is word text here but not in bash");
        }
        // ...and refuses a nonspacing combining mark, which bash accepts. So
        // DECOMPOSED text is where the two visibly differ: `é` written as
        // `e` + U+0301 is two words here and one there.
        assert!(!one_word('\u{301}'), "a combining mark is a separator here");
    }

    /// Alt-B and Alt-F, end to end. Every case here is what bash 5.2 does with
    /// the same keys, and readline answers to either case of the letter.
    #[test]
    fn the_alt_keys_move_by_a_word() {
        let mut ed = Editor::new();
        assert_eq!(
            submitted(&mut ed, b"echo foo bar baz\x1bbX\r"),
            "echo foo bar Xbaz"
        );
        assert_eq!(
            submitted(&mut ed, b"echo foo bar baz\x1bb\x1bbX\r"),
            "echo foo Xbar baz"
        );
        assert_eq!(submitted(&mut ed, b"echo foo-bar\x1bbX\r"), "echo foo-Xbar");
        // At either end the move is a no-op rather than an error.
        assert_eq!(submitted(&mut ed, b"echo foo\x01\x1bbX\r"), "Xecho foo");
        assert_eq!(submitted(&mut ed, b"echo foo\x1bfX\r"), "echo fooX");
        assert_eq!(
            submitted(&mut ed, b"echo foo bar\x01\x1bfX\r"),
            "echoX foo bar"
        );
        assert_eq!(
            submitted(&mut ed, b"echo foo bar\x01\x1bf\x1bfX\r"),
            "echo fooX bar"
        );
        // Uppercase is the same binding -- for all three letters, since each
        // is a separate arm and an unbound one types its byte instead.
        assert_eq!(submitted(&mut ed, b"echo foo bar\x1bBX\r"), "echo foo Xbar");
        assert_eq!(
            submitted(&mut ed, b"echo foo bar\x01\x1bFX\r"),
            "echoX foo bar"
        );
        let mut ed = Editor::new();
        assert_eq!(
            submitted(&mut ed, b"echo aa bb\x01\x1bD\x05\x19\r"),
            " aa bbecho"
        );
        // The cursor moves by BYTES over characters that are not one byte.
        assert_eq!(
            submitted(&mut ed, "echo 日本 x\x1bb\x1bbX\r".as_bytes()),
            "echo X日本 x"
        );
    }

    /// Alt-Backspace and Ctrl-W take DIFFERENT words, which is the whole
    /// reason both exist: one takes a path, the other its last segment.
    #[test]
    fn alt_backspace_and_ctrl_w_take_different_words() {
        let mut ed = Editor::new();
        assert_eq!(submitted(&mut ed, b"echo foo-bar\x1b\x7fX\r"), "echo foo-X");
        assert_eq!(submitted(&mut ed, b"echo foo-bar\x17X\r"), "echo X");
        // `ESC ^H` is the other spelling of the same key.
        assert_eq!(submitted(&mut ed, b"echo foo-bar\x1b\x08X\r"), "echo foo-X");
    }

    /// The Alt- kills feed the SAME buffer as Ctrl-K/U/W and join the same
    /// accumulation run, on the side each of them took from.
    #[test]
    fn the_alt_kills_feed_the_kill_buffer() {
        let mut ed = Editor::new();
        assert_eq!(
            submitted(&mut ed, b"echo foo-bar\x1b\x7f\x19\r"),
            "echo foo-bar"
        );
        // Alt-D is a FORWARD kill, so a second one appends: `aa` then ` bb`.
        let mut ed = Editor::new();
        let mut keys = b"echo aa bb cc\x01".to_vec();
        keys.extend(std::iter::repeat_n(b'\x06', 5));
        keys.extend_from_slice(b"\x1bd\x1bd\x05\x19\r");
        assert_eq!(submitted(&mut ed, &keys), "echo  ccaa bb");
        // ...and a Ctrl-W after one prepends to what it took, so the two
        // kinds of kill share one run rather than one each.
        let mut ed = Editor::new();
        let mut keys = b"echo aa bb cc\x01".to_vec();
        keys.extend(std::iter::repeat_n(b'\x06', 5));
        keys.extend_from_slice(b"\x1bd\x17\x05\x19\r");
        assert_eq!(submitted(&mut ed, &keys), " bb ccecho aa");
        // An Alt-D with nothing in front of it keeps the buffer, as every
        // other empty kill does.
        let mut ed = Editor::new();
        assert_eq!(
            submitted(&mut ed, b"echo aa bb\x17\x05\x1bd\x19\r"),
            "echo aa bb"
        );
        // Alt-Backspace is a BACKWARD kill, which only shows when it is the
        // SECOND kill of a run -- the same blind spot Ctrl-K has, since a
        // first kill lands the same way whichever side it is put on. Alt-D
        // first, so the buffer it prepends to is not empty.
        let mut ed = Editor::new();
        let mut keys = b"echo aa bb\x01".to_vec();
        keys.extend(std::iter::repeat_n(b'\x06', 5));
        keys.extend_from_slice(b"\x1bd\x1b\x7f\x05\x19\r");
        assert_eq!(submitted(&mut ed, &keys), " bbecho aa");
    }

    /// A meta byte that is NOT a binding still comes back as an ordinary key.
    /// This is where td-sh diverges from readline deliberately: bash discards
    /// it, and discarding it would take ESC-then-Enter with it.
    #[test]
    fn an_unbound_meta_byte_is_still_typed() {
        let mut ed = Editor::new();
        assert_eq!(submitted(&mut ed, b"echo hi\x1bzZ\r"), "echo hizZ");
        assert_eq!(submitted(&mut ed, b"echo hi\x1b\r"), "echo hi");
    }

    /// What a kill key takes, Ctrl-Y puts back -- and the cursor lands AFTER
    /// it, so a second Ctrl-Y inserts a second copy rather than overwriting.
    #[test]
    fn a_kill_can_be_yanked_back() {
        let mut ed = Editor::new();
        assert_eq!(
            submitted(&mut ed, b"echo abc def\x17\x19\r"),
            "echo abc def"
        );
        // The `X` proves where the cursor was left.
        assert_eq!(submitted(&mut ed, b"echo abc \x17\x19X\r"), "echo abc X");
        assert_eq!(
            submitted(&mut ed, b"echo abc def\x17\x19\x19\r"),
            "echo abc defdef"
        );
        // Ctrl-Y with nothing killed is a no-op, not an empty insert that
        // moves the cursor.
        let mut ed = Editor::new();
        assert_eq!(submitted(&mut ed, b"abc\x19X\r"), "abcX");
    }

    /// Consecutive kills ACCUMULATE, and on the side they were taken from --
    /// so `^W ^W` yanks the two words back in the order they were typed rather
    /// than reversed. Every case here is what bash 5.2 does with the same keys.
    #[test]
    fn consecutive_kills_accumulate_in_typing_order() {
        let mut ed = Editor::new();
        assert_eq!(
            submitted(&mut ed, b"echo abc def ghi\x17\x17\x19\r"),
            "echo abc def ghi"
        );
        assert_eq!(
            submitted(&mut ed, b"echo a b c d\x17\x17\x17\x19\r"),
            "echo a b c d"
        );
        // A FORWARD kill appends where a backward one prepends: Ctrl-K takes
        // `abc def`, Ctrl-U then takes `echo ` from in front of it.
        assert_eq!(
            submitted(
                &mut ed,
                b"echo abc def\x01\x06\x06\x06\x06\x06\x0b\x15\x19\r"
            ),
            "echo abc def"
        );
        // The same pair the other way round, which is the only way a Ctrl-K
        // is ever the SECOND kill of a run and so the only way its side
        // shows: Ctrl-U leaves the rest of the line with the cursor at its
        // start, and the Ctrl-K after it appends rather than prepending.
        assert_eq!(
            submitted(
                &mut ed,
                b"echo abc def\x01\x06\x06\x06\x06\x06\x15\x0b\x19\r"
            ),
            "echo abc def"
        );
    }

    /// The run is only ever CONSECUTIVE kills: any other key ends it, and the
    /// next kill starts the buffer over. A yank is one of those other keys,
    /// and so is a history recall, which replaces the whole line.
    #[test]
    fn a_key_that_is_not_a_kill_ends_the_run() {
        let mut ed = Editor::new();
        // Ctrl-B Ctrl-F leaves the cursor exactly where it was, so what breaks
        // the run is the KEY rather than the movement.
        assert_eq!(
            submitted(&mut ed, b"echo abc def ghi\x17\x02\x06\x17\x19\r"),
            "echo abc def "
        );
        // A yank between two kills likewise: the second Ctrl-W starts fresh,
        // so the third accumulates onto it alone.
        assert_eq!(
            submitted(&mut ed, b"echo abc def\x17\x19\x17\x17\x19\r"),
            "echo abc def"
        );
        // Ctrl-P: the recalled line's own Ctrl-W must not prepend to what was
        // killed off the line it replaced.
        let mut ed = Editor::new();
        ed.remember("echo hello world");
        assert_eq!(
            submitted(&mut ed, b"echo aa bb\x17\x10\x17\x19\r"),
            "echo hello world"
        );
    }

    /// A kill that takes NOTHING keeps the buffer -- Ctrl-K at the end of a
    /// line must not throw away what is in it -- but still ends the run.
    #[test]
    fn a_kill_that_takes_nothing_keeps_the_buffer_and_ends_the_run() {
        let mut ed = Editor::new();
        assert_eq!(
            submitted(&mut ed, b"echo abc\x01\x0b\x0b\x19\r"),
            "echo abc"
        );
        // The empty Ctrl-K sits between two kills: with the run ended, the
        // second Ctrl-W replaces `def` rather than prepending to it.
        let mut ed = Editor::new();
        assert_eq!(
            submitted(&mut ed, b"echo abc def\x17\x0b\x17\x19\r"),
            "echo abc "
        );
        // ...and with the run ALREADY closed, which is the case an operator
        // reaches by killing, moving, and pressing Ctrl-K at the end of a
        // line. Both branches keep the buffer, and only one of them was
        // reachable from the two cases above.
        let mut ed = Editor::new();
        assert_eq!(
            submitted(&mut ed, b"echo aa bb\x17\x02\x06\x0b\x19\r"),
            "echo aa bb"
        );
    }

    /// Every kill ends the run when it takes nothing, not only Ctrl-K. An
    /// empty Ctrl-W or Ctrl-U is what the cursor at column 0 gives.
    #[test]
    fn an_empty_kill_of_any_kind_ends_the_run() {
        // Ctrl-U leaves the cursor at column 0, so the key after it kills
        // nothing; the Ctrl-K then starts the buffer over rather than
        // appending `bb` to `echo aa `.
        for empty in [b'\x17', b'\x15', b'\x7f', b'\x04'] {
            let mut ed = Editor::new();
            let mut keys = b"echo aa bb\x01\x06\x06\x06\x06\x06\x06\x06\x06\x15".to_vec();
            keys.push(empty);
            keys.extend_from_slice(b"\x0b\x19\r");
            // Only Ctrl-D takes anything there: backspace at column 0 has
            // nothing before the cursor either, and it ends the run all the
            // same, which is the property.
            let want = match empty {
                b'\x04' => "b",
                _ => "bb",
            };
            assert_eq!(submitted(&mut ed, &keys), want, "key {empty:#04x}");
        }
    }

    /// Deleting a character is not killing it: neither key feeds the buffer,
    /// and neither clears it.
    #[test]
    fn backspace_and_delete_forward_are_not_kills() {
        let mut ed = Editor::new();
        // Ctrl-K fills the buffer with `abc` and Ctrl-Y puts it back; the
        // backspace then takes the `c` without the buffer noticing.
        assert_eq!(submitted(&mut ed, b"abc\x01\x0b\x19\x7f\x19\r"), "ababc");
        let mut ed = Editor::new();
        // Same with delete-forward, which is Ctrl-D anywhere but an empty line.
        assert_eq!(
            submitted(&mut ed, b"abc\x01\x0b\x19\x01\x04\x19\r"),
            "abcbc"
        );
    }

    /// Both halves work at the CURSOR: Ctrl-W takes the word in front of it
    /// rather than the rest of the line, and Ctrl-Y puts the buffer there
    /// rather than at the end.
    #[test]
    fn the_kill_and_the_yank_act_at_the_cursor() {
        let mut ed = Editor::new();
        // Cursor between `def` and `ghi`: the Ctrl-W takes `def` alone, and
        // Ctrl-E then puts the yank at the end so the two are told apart.
        let mut keys = b"echo abc def ghi\x01".to_vec();
        keys.extend(std::iter::repeat_n(b'\x06', 12));
        keys.extend_from_slice(b"\x17\x05\x19\r");
        assert_eq!(submitted(&mut ed, &keys), "echo abc  ghidef");
        // A yank with text after the cursor lands where the cursor is.
        let mut ed = Editor::new();
        assert_eq!(submitted(&mut ed, b"echo aa bb\x17\r"), "echo aa ");
        assert_eq!(
            submitted(&mut ed, b"echo XY\x01\x06\x06\x06\x06\x06\x19\r"),
            "echo bbXY"
        );
    }

    /// The buffer outlives the LINE, which is what makes the kill keys a way
    /// to move text between commands.
    #[test]
    fn the_kill_buffer_outlives_the_line() {
        let mut ed = Editor::new();
        assert_eq!(submitted(&mut ed, b"echo abc def\x17\r"), "echo abc ");
        assert_eq!(submitted(&mut ed, b"echo one \x19\r"), "echo one def");
        // The RUN does not, though nothing can tell: a fresh line's buffer is
        // empty, so its first kill takes nothing and closes the run itself
        // whatever it inherited. This pins only that the Ctrl-W replaces
        // `def` rather than prepending `two` to it.
        assert_eq!(
            submitted(&mut ed, b"echo one two\x17\x19\r"),
            "echo one two"
        );
    }

    /// The buffer is text rather than bytes, so a kill that ends mid-character
    /// is not representable and a yank cannot split one. The `X` is what pins
    /// the cursor: it moves by BYTES, and a count of CHARACTERS would leave it
    /// inside the `本` here rather than past the `x`.
    #[test]
    fn a_multibyte_kill_round_trips() {
        let mut ed = Editor::new();
        let keys = "echo 日本語 x\x17\x17\x19X\r".as_bytes();
        assert_eq!(submitted(&mut ed, keys), "echo 日本語 xX");
    }

    /// History browsing parks the draft, walks both ways, and stops at both
    /// ends rather than wrapping.
    #[test]
    fn history_browsing_parks_the_draft_and_stops_at_the_ends() {
        let ed = hist(&["first", "second"]);
        let (mut browse, mut buf, mut pos, mut draft) =
            (2usize, "typing".to_string(), 6usize, String::new());

        ed.browse(-1, &mut browse, &mut buf, &mut pos, &mut draft);
        assert_eq!((buf.as_str(), draft.as_str()), ("second", "typing"));
        assert_eq!(
            pos,
            buf.len(),
            "the cursor lands at the end of a recalled line"
        );
        ed.browse(-1, &mut browse, &mut buf, &mut pos, &mut draft);
        assert_eq!(buf, "first");
        // Past the oldest entry, nothing moves.
        ed.browse(-1, &mut browse, &mut buf, &mut pos, &mut draft);
        assert_eq!((buf.as_str(), browse), ("first", 0));
        // ... and back down to the parked draft.
        ed.browse(1, &mut browse, &mut buf, &mut pos, &mut draft);
        assert_eq!(buf, "second");
        ed.browse(1, &mut browse, &mut buf, &mut pos, &mut draft);
        assert_eq!(buf, "typing", "the line being typed came back");
        ed.browse(1, &mut browse, &mut buf, &mut pos, &mut draft);
        assert_eq!((buf.as_str(), browse), ("typing", 2));
    }

    /// Blanks and immediate repeats are not kept, and the list stays bounded.
    #[test]
    fn the_history_skips_blanks_and_repeats() {
        let mut ed = Editor::new();
        ed.remember("echo one");
        ed.remember("echo one");
        ed.remember("   ");
        ed.remember("");
        ed.remember("echo two");
        assert_eq!(
            ed.history,
            vec!["echo one".to_string(), "echo two".to_string()]
        );

        let mut ed = Editor::new();
        for i in 0..HISTORY_DEFAULT + 10 {
            ed.remember(&format!("line {i}"));
        }
        assert_eq!(ed.history.len(), HISTORY_DEFAULT);
        assert_eq!(ed.history.first().map(String::as_str), Some("line 10"));
    }

    #[test]
    fn a_redirected_stdout_is_never_drawn_on() {
        // The editor draws escape sequences. Choosing a file or a pipe would put
        // them in the operator's output and leave them typing blind, so a
        // candidate that is not a terminal is not a candidate.
        let path = std::env::temp_dir().join(format!("td-sh-sink-{}", std::process::id()));
        let one = std::fs::File::create(&path).unwrap();
        let two = std::fs::File::open("/dev/null").unwrap();
        assert!(pick_sink([one.as_fd(), two.as_fd()]).is_none());
        assert!(pick_sink([two.as_fd(), one.as_fd()]).is_none());
        let _ = std::fs::remove_file(&path);
    }

    /// Drive the whole editor with a keystroke script and no terminal at all.
    fn typed(ed: &mut Editor, keys: &[u8], width: u16, interruptible: bool) -> (Input, String) {
        // A world with nothing in it, so Tab is a literal tab -- what the
        // editor did before completion existed, and what every test here but
        // the completion ones is about.
        let c = |_: &str| Vec::new();
        let e = |_: &str, _: &str| Vec::new();
        let comp = complete::Source {
            admission: &crate::exec::ShellAllowance::default(),
            commands: &c,
            entries: &e,
        };
        typed_in(ed, keys, width, interruptible, &comp)
    }

    fn typed_in(
        ed: &mut Editor,
        keys: &[u8],
        width: u16,
        interruptible: bool,
        comp: &complete::Source<'_>,
    ) -> (Input, String) {
        let mut src = keys.iter().copied();
        let mut next = || src.next();
        let mut size = || (width != 0).then_some((width, None));
        let mut k = Keys {
            next: &mut next,
            size: &mut size,
            intr: Some(0x03),
            eof: Some(0x04),
        };
        let mut out: Vec<u8> = Vec::new();
        let got = ed.edit("$ ", &mut k, &mut out, interruptible, comp);
        (got, String::from_utf8_lossy(&out).into_owned())
    }

    /// The empty rows above a prompt that starts in the first column.
    fn above(kind: Kind) -> usize {
        usize::from(!kind.xenl)
    }

    /// The rows with text, joined by line ends, and the cursor.
    type Shot = (String, (usize, usize));

    /// A terminal the editor draws on, and what the read ended with.
    struct Screen {
        got: Input,
        model: Rc<RefCell<Model>>,
        /// Writes since the last key was read, at each key.
        writes: Vec<usize>,
    }

    struct Wire(Rc<RefCell<Model>>, Rc<Cell<usize>>);

    impl Write for Wire {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .borrow_mut()
                .feed(std::str::from_utf8(bytes).unwrap());
            self.1.set(self.1.get() + 1);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Type `keys` on a screen, and look at it before each of them and after
    /// the last. `on` runs before each key, with its number.
    fn shown_as(
        ed: &mut Editor,
        kind: Kind,
        (width, height): (usize, usize),
        prompt: &str,
        keys: &[u8],
        comp: &complete::Source<'_>,
        on: &mut dyn FnMut(usize, &mut Model),
    ) -> (Screen, Vec<Shot>) {
        let model = Rc::new(RefCell::new(Model::new(kind, width, height)));
        let count = Rc::new(Cell::new(0));
        let mut wire = Wire(model.clone(), count.clone());
        ed.set_terminal(kind.single.then_some("td-term"));
        let mut shots = Vec::new();
        let mut writes = Vec::new();
        let mut src = keys.iter().copied();
        let mut next = || {
            let mut model = model.borrow_mut();
            shots.push((model.text().join("\n"), model.cursor()));
            writes.push(count.take());
            on(shots.len() - 1, &mut model);
            src.next()
        };
        let mut size = || {
            let terminal = model.borrow().terminal();
            Some((terminal.width?, terminal.height))
        };
        let mut k = Keys {
            next: &mut next,
            size: &mut size,
            intr: Some(0x03),
            eof: Some(0x04),
        };
        let got = ed.edit(prompt, &mut k, &mut wire, true, comp);
        ed.set_terminal(None);
        (Screen { got, model, writes }, shots)
    }

    fn shown(
        ed: &mut Editor,
        kind: Kind,
        size: (usize, usize),
        keys: &[u8],
    ) -> (Screen, Vec<Shot>) {
        let c = |_: &str| Vec::new();
        let e = |_: &str, _: &str| Vec::new();
        let comp = complete::Source {
            admission: &crate::exec::ShellAllowance::default(),
            commands: &c,
            entries: &e,
        };
        shown_as(ed, kind, size, "$ ", keys, &comp, &mut |_, _| {})
    }

    fn submitted(ed: &mut Editor, keys: &[u8]) -> String {
        match typed(ed, keys, 80, true).0 {
            Input::Line(text) => text,
            Input::Eof => "<eof>".to_string(),
            Input::Interrupted => "<int>".to_string(),
        }
    }

    #[test]
    fn a_refused_completion_leaves_the_line_unchanged() {
        let a = crate::allocation::Alloc::new(0);
        let comp = complete::Source {
            admission: &a,
            commands: &|_| vec!["echo".into()],
            entries: &|_, _| Vec::new(),
        };
        let (got, _) = typed_in(&mut Editor::new(), b"ec\t\r", 80, true, &comp);
        assert!(matches!(got,Input::Line(ref t) if t=="ec"));
    }

    #[test]
    fn refusal_after_matching_preserves_text_and_cursor() {
        let commands = |_: &str| vec!["echo".repeat(64)];
        let entries = |_: &str, _: &str| Vec::new();
        // Find the first allowance that finishes the match. Inserting
        // it into the short line then needs one more reservation.
        let limit = (0..64)
            .find(|&n| {
                let a = crate::allocation::Alloc::new(n);
                let src = complete::Source {
                    admission: &a,
                    commands: &commands,
                    entries: &entries,
                };
                matches!(complete::complete("ec!", 2, &src), Ok(Some(_)))
            })
            .unwrap();
        let a = crate::allocation::Alloc::new(limit);
        let src = complete::Source {
            admission: &a,
            commands: &commands,
            entries: &entries,
        };
        let (got, _) = typed_in(&mut Editor::new(), b"ec!\x1b[D\tz\r", 80, true, &src);
        assert!(matches!(got,Input::Line(ref t) if t=="ecz!"));
    }

    /// Tab completes the word under the cursor, a SECOND Tab lists what it
    /// could not choose between, and with nothing to complete the byte is
    /// still TYPED -- which is what `<<-EOF` depends on.
    #[test]
    fn tab_completes_and_a_second_tab_lists() {
        let mut ed = Editor::new();
        let cmds: Vec<String> = ["echo", "echoes"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let c = |p: &str| cmds.iter().filter(|s| s.starts_with(p)).cloned().collect();
        // TWO entries, so a Tab on an empty word would LIST -- which is what
        // the unique-match case below has to not do.
        let e = |_: &str, p: &str| {
            [("elm".to_string(), true), ("zed".to_string(), false)]
                .into_iter()
                .filter(|(n, _)| n.starts_with(p))
                .collect()
        };
        let comp = complete::Source {
            admission: &crate::exec::ShellAllowance::default(),
            commands: &c,
            entries: &e,
        };
        // One Tab puts the shared prefix in and lists nothing.
        let (got, drawn) = typed_in(&mut ed, b"ec\t\r", 80, true, &comp);
        assert!(matches!(got, Input::Line(ref t) if t == "echo"), "{got:?}");
        assert!(!drawn.contains("echoes"), "one Tab listed: {drawn:?}");
        // A second one adds nothing, so it lists both instead.
        let (got, drawn) = typed_in(&mut ed, b"ec\t\t\r", 80, true, &comp);
        assert!(matches!(got, Input::Line(ref t) if t == "echo"), "{got:?}");
        assert!(drawn.contains("echo    echoes\n"), "no listing: {drawn:?}");
        // A key between the two Tabs clears it, as ash's `lastWasTab` is.
        let (_, drawn) = typed_in(&mut ed, b"ec\t\x06\t\r", 80, true, &comp);
        assert!(
            !drawn.contains("echo    echoes\n"),
            "listed anyway: {drawn:?}"
        );
        // A unique match finishes the word with a space, a directory with `/`.
        let (got, _) = typed_in(&mut ed, b"echoe\t\r", 80, true, &comp);
        assert!(
            matches!(got, Input::Line(ref t) if t == "echoes "),
            "{got:?}"
        );
        let (got, _) = typed_in(&mut ed, b"cat e\t\r", 80, true, &comp);
        assert!(
            matches!(got, Input::Line(ref t) if t == "cat elm/"),
            "{got:?}"
        );
        // Nothing matches: the tab is typed.
        let (got, _) = typed_in(&mut ed, b"zz\t\r", 80, true, &comp);
        assert!(matches!(got, Input::Line(ref t) if t == "zz\t"), "{got:?}");
        // A UNIQUE match finished the word, so the Tab after it is not a
        // double-tab: without that, `echoe<Tab><Tab>` sees an empty word past
        // a command and dumps the whole directory.
        let (_, drawn) = typed_in(&mut ed, b"echoe\t\t\r", 80, true, &comp);
        assert!(
            !drawn.contains("elm"),
            "the second Tab listed a directory: {drawn:?}"
        );
        // ...and the Tab after a LISTING does nothing, with the one after that
        // listing again -- so four Tabs print two listings, not three.
        let (_, drawn) = typed_in(&mut ed, b"ec\t\t\t\t\r", 80, true, &comp);
        assert_eq!(drawn.matches("echo    echoes\n").count(), 2, "{drawn:?}");
    }

    #[test]
    fn the_editing_keys_move_and_cut_the_line() {
        let mut ed = Editor::new();
        // Ctrl-A to the start, Ctrl-F twice, insert, Ctrl-E to the end.
        assert_eq!(submitted(&mut ed, b"cde\x01\x06\x06X\x05Z\r"), "cdXeZ");
        // Ctrl-K cuts to the end, Ctrl-U to the start.
        assert_eq!(
            submitted(&mut ed, b"keep-this\x02\x02\x02\x02\x0b\r"),
            "keep-"
        );
        assert_eq!(submitted(&mut ed, b"drop me\x15kept\r"), "kept");
        // Ctrl-W takes the word before the cursor. readline's rubout skips the
        // blanks BEFORE the word and stops at the ones after it.
        assert_eq!(submitted(&mut ed, b"one two   three\x17\r"), "one two   ");
        assert_eq!(submitted(&mut ed, b"one two   \x17\r"), "one ");
        // Backspace, both spellings, and delete-forward mid-line.
        assert_eq!(submitted(&mut ed, b"abc\x7f\x08d\r"), "ad");
        assert_eq!(submitted(&mut ed, b"abc\x01\x04\r"), "bc");
    }

    #[test]
    fn the_arrows_arrive_as_escape_sequences() {
        let mut ed = Editor::new();
        assert_eq!(submitted(&mut ed, b"ac\x1b[DB\r"), "aBc");
        assert_eq!(submitted(&mut ed, b"ab\x1b[D\x1b[CX\r"), "abX");
        assert_eq!(submitted(&mut ed, b"bc\x1b[HA\r"), "Abc");
        assert_eq!(submitted(&mut ed, b"ab\x1b[H\x1b[FZ\r"), "abZ");
        // Delete (`ESC [ 3 ~`) removes forward; the parameter is what tells it
        // apart from Home, so the sequence has to be read past the digit.
        assert_eq!(submitted(&mut ed, b"abc\x1b[H\x1b[3~\r"), "bc");
        // Ctrl-Left is `ESC [ 1 ; 5 D`: consumed WHOLE, or `5D` lands in the
        // line. It moves one character here, which is what `D` means.
        assert_eq!(submitted(&mut ed, b"ac\x1b[1;5DB\r"), "aBc");
        // An unknown sequence is swallowed rather than typed.
        assert_eq!(submitted(&mut ed, b"ab\x1b[15~\r"), "ab");
        // ESC followed by a byte that starts no sequence and is no BINDING:
        // the byte comes back, so ESC-then-Enter submits rather than eating
        // the Enter. `z` rather than `b`, which is Alt-B -- see
        // `an_unbound_meta_byte_is_still_typed`.
        assert_eq!(submitted(&mut ed, b"ab\x1b\r"), "ab");
        assert_eq!(submitted(&mut ed, b"a\x1bz\r"), "az");
    }

    #[test]
    fn a_tab_is_typed_and_reaches_the_next_stop() {
        let mut ed = Editor::new();
        // `<<-EOF` is a here-doc whose point is the leading tab, so it has to be
        // enterable; dropping it silently is the one wrong answer.
        assert_eq!(submitted(&mut ed, b"a\tb\r"), "a\tb");
        assert_eq!(submitted(&mut ed, b"\tcat <<-EOF\r"), "\tcat <<-EOF");
        let (_, shots) = shown(&mut ed, XTERM, (40, 5), b"a\tb\x02\x02");
        assert_eq!(shots[3], ("$ a     b".into(), (0, 9)));
        assert_eq!(shots[5], ("$ a     b".into(), (0, 3)));
        // Backspacing over it removes one character, not a column of them.
        assert_eq!(submitted(&mut ed, b"a\tb\x7f\x7f\r"), "a");
    }

    /// The whole lines a paste still holds.
    fn waiting(ed: &mut Editor) -> Vec<String> {
        let admission = crate::allocation::Alloc::UNLIMITED;
        std::iter::from_fn(|| ed.paste.line(&admission).unwrap()).collect()
    }

    /// Every line of a marked paste is read here, one per read, and nothing is
    /// left in the terminal for the command the first one starts.
    #[test]
    fn a_marked_paste_is_read_a_line_at_a_time() {
        let mut ed = Editor::new();
        let keys = b"\x1b[200~ssh box\ncd src\r\nmake\r\r\n\tls\x1b[201~";
        let mut lines = vec![submitted(&mut ed, keys)];
        // No key is needed, or read, while a whole line is waiting.
        lines.extend(waiting(&mut ed));
        assert_eq!(lines, ["ssh box", "cd src", "make", ""]);
        // The last line had no newline, so it waits to be finished.
        assert_eq!(submitted(&mut ed, b" -l\r"), "\tls -l");
        assert_eq!(submitted(&mut ed, b"next\r"), "next");
    }

    #[test]
    fn a_paste_goes_in_at_the_cursor() {
        let mut ed = Editor::new();
        // One line: the cursor ends after what was pasted.
        let keys = b"echo d\x1b[D\x1b[200~a b\x1b[201~c\r";
        assert_eq!(submitted(&mut ed, keys), "echo a bcd");
        // Several: what was after the cursor follows the last of them.
        let keys = b"echo d\x1b[D\x1b[200~a\necho b\x1b[201~";
        assert_eq!(submitted(&mut ed, keys), "echo a");
        assert_eq!(submitted(&mut ed, b"c\r"), "echo bcd");
        // An empty paste changes nothing.
        let keys = b"ab\x1b[D\x1b[200~\x1b[201~x\r";
        assert_eq!(submitted(&mut ed, keys), "axb");
    }

    /// Pasted control characters are not keys: no interrupt, no end of input, no
    /// history, and nothing that looks like the start of the end mark ends it.
    #[test]
    fn a_paste_holds_text_and_not_keys() {
        let mut ed = Editor::new();
        let keys = b"\x1b[200~a\x03\x04\x10\x7f\x1b[201\x1b\x1b[20\xc3\xa9\xff\xc2\x9bz\x1b[201~\r";
        assert_eq!(submitted(&mut ed, keys), "a[201[20\u{e9}z");
        // Input that ends inside a paste is end of input.
        assert_eq!(submitted(&mut ed, b"\x1b[200~rm x\n"), "<eof>");
        assert_eq!(submitted(&mut ed, b"ok\r"), "ok");
    }

    #[test]
    fn a_discarded_paste_does_not_run() {
        let mut ed = Editor::new();
        let keys = b"\x1b[200~one\ntwo\nthree\x1b[201~";
        assert_eq!(submitted(&mut ed, keys), "one");
        assert_eq!(ed.discard_paste(), 2);
        assert_eq!(ed.discard_paste(), 0);
        assert_eq!(submitted(&mut ed, b"typed\r"), "typed");
    }

    /// A paste that cannot be held is refused whole, read to its end, and leaves
    /// the line as it was.
    #[test]
    fn a_refused_paste_runs_none_of_its_lines() {
        for (size, taken) in [(PASTE_MAX, true), (PASTE_MAX + 1, false)] {
            let mut keys = b"ab\x1b[200~".to_vec();
            keys.extend(b"rm x\n".iter().cycle().take(size));
            keys.extend(b"\x1b[201~c\r");
            let mut ed = Editor::new();
            let (got, drawn) = typed(&mut ed, &keys, 80, true);
            let want = if taken { "abrm x" } else { "abc" };
            assert!(matches!(got, Input::Line(line) if line == want));
            assert_eq!(drawn.contains("paste too long"), !taken);
            assert_eq!(waiting(&mut ed).is_empty(), !taken);
        }
    }

    /// Whichever reservation is refused, the operator is told and no line of the
    /// paste is left to run.
    #[test]
    fn a_paste_there_is_no_memory_for_runs_none_of_its_lines() {
        let c = |_: &str| Vec::new();
        let e = |_: &str, _: &str| Vec::new();
        for (keys, taken, reservations) in [
            (&b"ab\x1b[200~rm x\nrm y\n\x1b[201~c\r"[..], "abrm x", 3),
            (b"ab\x1b[200~rm x\x1b[201~c\r", "abrm xc", 2),
        ] {
            let mut refusals = 0;
            loop {
                let admission = crate::allocation::Alloc::new(refusals);
                let comp = complete::Source {
                    admission: &admission,
                    commands: &c,
                    entries: &e,
                };
                let mut ed = Editor::new();
                let (got, drawn) = typed_in(&mut ed, keys, 80, true, &comp);
                let Input::Line(line) = got else {
                    panic!("{got:?}");
                };
                if line == taken {
                    break;
                }
                assert!(drawn.contains("no memory for the"), "{refusals}: {drawn}");
                assert!(ed.paste.text.is_empty(), "{refusals}");
                refusals += 1;
            }
            // Its bytes, its text and a line taken from that.
            assert!(refusals >= reservations, "{refusals}");
        }

        // Refused between two lines, the rest does not run without the first.
        let mut paste = Paste {
            text: "one\ntwo\n".to_string(),
            ..Paste::default()
        };
        assert!(paste.line(&crate::allocation::Alloc::new(0)).is_err());
        assert_eq!(paste.line(&crate::allocation::Alloc::UNLIMITED), Ok(None));
    }

    #[test]
    fn an_ignored_interrupt_is_an_ignored_keystroke() {
        let mut ed = Editor::new();
        // `trap '' INT` in force: the byte stands in for a signal that does
        // nothing, so it does nothing here either.
        let (got, _) = typed(&mut ed, b"keep\x03 going\r", 80, false);
        assert!(
            matches!(got, Input::Line(ref t) if t == "keep going"),
            "{got:?}"
        );
        // Interruptible: the line is abandoned and the shell told so.
        let (got, drawn) = typed(&mut ed, b"junk\x03", 80, true);
        assert!(matches!(got, Input::Interrupted), "{got:?}");
        assert!(drawn.ends_with("^C\n"), "no ^C echo: {drawn:?}");
    }

    /// `stty intr ''` disables the character rather than binding it to NUL, so a
    /// NUL keystroke is a control byte like any other -- not an interrupt, and
    /// not the end of the session.
    #[test]
    fn a_disabled_control_character_is_not_a_keystroke() {
        let mut ed = Editor::new();
        let mut src = b"a\x00b\r".iter().copied();
        let mut next = || src.next();
        let mut size = || Some((80, None));
        let mut k = Keys {
            next: &mut next,
            size: &mut size,
            intr: None,
            eof: None,
        };
        let mut out: Vec<u8> = Vec::new();
        let c = |_: &str| Vec::new();
        let e = |_: &str, _: &str| Vec::new();
        let got = ed.edit(
            "$ ",
            &mut k,
            &mut out,
            true,
            &complete::Source {
                admission: &crate::exec::ShellAllowance::default(),
                commands: &c,
                entries: &e,
            },
        );
        assert!(matches!(got, Input::Line(ref t) if t == "ab"), "{got:?}");
    }

    #[test]
    fn end_of_input_is_told_apart_from_delete_forward() {
        let mut ed = Editor::new();
        // Ctrl-D on an empty line ends the session, on its own row.
        let (got, drawn) = typed(&mut ed, b"\x04", 80, true);
        assert!(matches!(got, Input::Eof), "{got:?}");
        assert!(
            drawn.ends_with('\n'),
            "the cursor was left on the prompt: {drawn:?}"
        );
        // Mid-line it deletes forward, so a stray one cannot end it.
        assert_eq!(submitted(&mut ed, b"abc\x02\x04\r"), "ab");
        // A closed stdin mid-line is end of input, not an empty line.
        assert!(matches!(typed(&mut ed, b"half", 80, true).0, Input::Eof));
    }

    fn hist_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("td-sh-hist-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A line entered is appended to the file as it is entered, and the next
    /// session starts with it. Appending per line rather than rewriting at
    /// exit is what lets two shells INTERLEAVE instead of the last one out
    /// discarding the other's lines.
    #[test]
    fn the_history_outlives_the_session_and_two_shells_interleave() {
        let dir = hist_dir("outlives");
        let path = dir.join("h");
        let mut sh = crate::exec::Shell::new_for_test();
        sh.set_var("HISTFILE", &path.to_string_lossy()).unwrap();

        let mut a = Editor::new();
        a.open_history(&mut sh);
        a.remember("one");
        // Written as it was entered, not held until something closes.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");

        // A SECOND shell, opened while the first is still running.
        let mut b = Editor::new();
        b.open_history(&mut sh);
        assert_eq!(b.history, ["one"]);
        b.remember("two");
        a.remember("three");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\nthree\n");

        // A third session sees all three, in the order they were typed.
        let mut c = Editor::new();
        c.open_history(&mut sh);
        assert_eq!(c.history, ["one", "two", "three"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file is trimmed LAZILY -- only once it runs `trim_slack` lines
    /// past what is kept -- and the trim keeps the newest lines. Rewriting on
    /// every command would turn one append into a whole-file read and write.
    #[test]
    fn the_file_is_trimmed_lazily_and_keeps_the_newest() {
        let dir = hist_dir("trim");
        let path = dir.join("h");
        let mut sh = crate::exec::Shell::new_for_test();
        sh.set_var("HISTFILE", &path.to_string_lossy()).unwrap();
        sh.set_var("HISTFILESIZE", "4").unwrap();
        let mut ed = Editor::new();
        ed.open_history(&mut sh);
        assert_eq!(ed.max.get(), 4);

        // Up to the threshold the file only grows: 16 lines is 4 * 4, and the
        // trim fires when the count goes PAST it.
        for i in 0..16 {
            ed.remember(&format!("line{i}"));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 16);
        ed.remember("line16");
        // Now rewritten to the last four, newest last.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "line13\nline14\nline15\nline16\n"
        );
        // ...and the in-memory list agrees with the file.
        assert_eq!(ed.history, ["line13", "line14", "line15", "line16"]);
        // No temporary left beside it.
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left.len(), 1, "a temporary was left behind: {left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A trim writes what is in the FILE, not what this session remembers, so
    /// a sibling shell's lines survive it.
    #[test]
    fn a_trim_keeps_a_sibling_shells_lines() {
        let dir = hist_dir("sibling");
        let path = dir.join("h");
        let mut sh = crate::exec::Shell::new_for_test();
        sh.set_var("HISTFILE", &path.to_string_lossy()).unwrap();
        sh.set_var("HISTFILESIZE", "2").unwrap();
        let mut a = Editor::new();
        a.open_history(&mut sh);
        for i in 0..8 {
            a.remember(&format!("a{i}"));
        }
        // A sibling appends without this session knowing.
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            f.write_all(b"sibling\n").unwrap();
        }
        // ...and the next line takes the count past 2 * 4 and trims.
        a.remember("a8");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "sibling\na8\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A trim writes through a name anyone who can write to the directory can
    /// guess -- a pid -- so it must not FOLLOW what is already there. With a
    /// symlink in the way the trim declines and the target is untouched;
    /// `create(true).truncate(true)` would have written the operator's history
    /// over it.
    #[test]
    fn a_trim_refuses_to_follow_a_symlink_at_its_temporary() {
        let dir = hist_dir("symlink");
        let path = dir.join("h");
        let decoy = dir.join("decoy");
        std::fs::write(&decoy, "PRECIOUS\n").unwrap();
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(format!(".{}.new", std::process::id()));
        std::os::unix::fs::symlink(&decoy, PathBuf::from(&tmp)).unwrap();

        let mut sh = crate::exec::Shell::new_for_test();
        sh.set_var("HISTFILE", &path.to_string_lossy()).unwrap();
        sh.set_var("HISTFILESIZE", "2").unwrap();
        let mut ed = Editor::new();
        ed.open_history(&mut sh);
        for i in 0..10 {
            ed.remember(&format!("x{i}"));
        }
        assert_eq!(
            std::fs::read_to_string(&decoy).unwrap(),
            "PRECIOUS\n",
            "the decoy was written"
        );
        // The trim declined, so the history is whole rather than truncated --
        // and the symlink is still there, since it was never ours to remove.
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 10);
        assert!(std::fs::symlink_metadata(PathBuf::from(&tmp)).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A trim renames over what the path RESOLVES to, so a symlinked
    /// `HISTFILE` is still a symlink afterwards. Renaming over the link would
    /// replace it with a regular file and leave the target at whatever line it
    /// held when the first trim ran, with nothing saying so.
    #[test]
    fn a_trim_keeps_a_symlinked_history_a_symlink() {
        let dir = hist_dir("symtarget");
        let real = dir.join("real");
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut sh = crate::exec::Shell::new_for_test();
        sh.set_var("HISTFILE", &link.to_string_lossy()).unwrap();
        sh.set_var("HISTFILESIZE", "2").unwrap();
        let mut ed = Editor::new();
        ed.open_history(&mut sh);
        for i in 0..10 {
            ed.remember(&format!("y{i}"));
        }
        assert!(
            std::fs::symlink_metadata(&link).unwrap().is_symlink(),
            "the link was replaced"
        );
        // The trim fired on `y8`, keeping two, and `y9` was appended after it:
        // between trims the file is allowed to stand above the kept size,
        // which is what makes trimming lazy.
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "y7\ny8\ny9\n");
        // ...and appending after the trim still reaches the target.
        ed.remember("after");
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            "y7\ny8\ny9\nafter\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `HISTFILE` naming something that is not a history cannot cost the
    /// shell its first prompt: the read is bounded, and bounded from the END,
    /// since the end is what is kept.
    #[test]
    fn the_load_is_bounded_and_reads_the_tail() {
        let dir = hist_dir("bounded");
        let path = dir.join("big");
        // Past the window, so the read seeks: the last lines are the ones
        // that come back, and the fragment the cut landed in does not.
        let mut body = String::new();
        let mut n = 0u32;
        let window = 1 << 16;
        while body.len() < (window as usize) + 4096 {
            body.push_str(&format!("cmd{n}\n"));
            n += 1;
        }
        std::fs::write(&path, &body).unwrap();
        let kept = read_history(&path, 3, window).unwrap().kept;
        assert_eq!(
            kept,
            [
                format!("cmd{}", n - 3),
                format!("cmd{}", n - 2),
                format!("cmd{}", n - 1)
            ]
        );
        // Every line that came back is whole -- the partial one at the window's
        // edge was dropped rather than offered as a command.
        let all = read_history(&path, 100_000, window).unwrap().kept;
        assert!(
            all.iter().all(|l| l.starts_with("cmd")),
            "a fragment survived: {:?}",
            all.first()
        );
        // A device is no history: nothing is loaded, and no trim replaces it.
        let window = HISTORY_READ_MAX;
        assert!(read_history(Path::new("/dev/zero"), 5, window).is_none());
        assert!(rewrite_history(Path::new("/dev/null"), 5, window).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file larger than the window: with enough lines inside it a trim is
    /// due at once, and with fewer than are to be kept none ever drops the
    /// lines that were not read.
    #[test]
    fn a_trim_never_drops_a_line_it_was_to_keep() {
        let dir = td_fs::TempDir::new("td-sh-hist-clipped").unwrap();
        let path = dir.path().join("h");
        std::fs::write(&path, "aaaa\nbbbb\ncccc\ndddd\n").unwrap();
        // The window holds two whole lines: the cut lands inside `bbbb`.
        let window = 12;
        let l = read_history(&path, 2, window).unwrap();
        assert_eq!(l.kept, ["cccc", "dddd"]);
        assert!(!l.partial(2));
        assert_eq!(l.lines(2), usize::MAX, "a trim is due");

        let l = read_history(&path, 3, window).unwrap();
        assert!(l.partial(3));
        assert_eq!(l.lines(3), 2);
        assert_eq!(rewrite_history(&path, 3, window), Some(2));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "aaaa\nbbbb\ncccc\ndddd\n"
        );
        assert_eq!(rewrite_history(&path, 2, window), Some(2));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "cccc\ndddd\n");
    }

    /// `HISTFILESIZE` above the default keeps that many, across a session: at
    /// the number nothing is lost, and one past it the oldest is.
    #[test]
    fn a_large_histfilesize_is_kept_whole() {
        let dir = td_fs::TempDir::new("td-sh-hist-large").unwrap();
        let path = dir.path().join("h");
        let size = HISTORY_DEFAULT + 2_000;
        let body: String = (0..size).map(|i| format!("cmd{i}\n")).collect();
        std::fs::write(&path, &body).unwrap();
        let mut sh = crate::exec::Shell::new_for_test();
        sh.set_var("HISTFILE", &path.to_string_lossy()).unwrap();
        sh.set_var("HISTFILESIZE", &size.to_string()).unwrap();
        let mut ed = Editor::new();
        ed.open_history(&mut sh);
        assert_eq!(ed.history.len(), size);
        assert_eq!(ed.history.first().map(String::as_str), Some("cmd0"));
        ed.remember("one more");
        assert_eq!(ed.history.len(), size);
        assert_eq!(ed.history.first().map(String::as_str), Some("cmd1"));
        // The file runs on until the slack is used, then holds the newest.
        for i in 0..TRIM_SLACK_MAX - 1 {
            ed.remember(&format!("more{i}"));
        }
        let lines = || std::fs::read_to_string(&path).unwrap().lines().count();
        assert_eq!(lines(), size + TRIM_SLACK_MAX);
        ed.remember("the last");
        assert_eq!(lines(), size);
    }

    /// A relative `HISTFILE` follows the SHELL's directory, not the process's
    /// -- `cd` moves only the former, and a profile that cd's runs before the
    /// history is opened.
    #[test]
    fn a_relative_history_file_follows_the_shell() {
        let dir = hist_dir("relative");
        let mut sh = crate::exec::Shell::new_for_test();
        sh.cwd = crate::exec::Cwd::at(&sh.allowance, dir.clone());
        sh.set_var("HISTFILE", "kept-here").unwrap();
        assert_eq!(history_path(&mut sh), Some(dir.join("kept-here")));
        // The VARIABLE keeps what was written into it; only the file this
        // session opens is absolute.
        assert_eq!(sh.get_var("HISTFILE").as_deref(), Some("kept-here"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file is created 0600 and KEEPS whatever mode it has across a trim,
    /// which puts a new inode in place of the old one. Asserted as "nothing
    /// for group or other" rather than as an exact number, since the mode a
    /// create asks for is masked by the process umask.
    #[test]
    fn the_history_is_private_and_a_trim_does_not_reset_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = hist_dir("mode");
        let path = dir.join("h");
        let mut sh = crate::exec::Shell::new_for_test();
        sh.set_var("HISTFILE", &path.to_string_lossy()).unwrap();
        sh.set_var("HISTFILESIZE", "2").unwrap();
        let mut ed = Editor::new();
        ed.open_history(&mut sh);
        ed.remember("secret");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o077,
            0,
            "a history readable by anyone else: {:o}",
            mode
        );
        // A mode the operator chose survives the trim.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        for i in 0..10 {
            ed.remember(&format!("z{i}"));
        }
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o400, "the trim reset the mode: {mode:o}");
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file left ending mid-line gets that line ended before the next one is
    /// appended. Without it the two GLUE, and the pair reads back as a single
    /// history entry naming a command nobody typed.
    #[test]
    fn a_file_cut_off_mid_line_does_not_glue_the_next_command_on() {
        let dir = hist_dir("glue");
        let path = dir.join("h");
        std::fs::write(&path, b"alpha\nbeta").unwrap();
        let mut sh = crate::exec::Shell::new_for_test();
        sh.set_var("HISTFILE", &path.to_string_lossy()).unwrap();
        let mut ed = Editor::new();
        ed.open_history(&mut sh);
        ed.remember("gamma");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "alpha\nbeta\ngamma\n"
        );
        // Once, not before every line.
        ed.remember("delta");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "alpha\nbeta\ngamma\ndelta\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A trim that cannot READ the file must not write over it. Reading
    /// nothing and rewriting that is a trim that ERASES a history which was
    /// merely unreadable for an instant, and reports success.
    #[test]
    fn a_trim_that_cannot_read_leaves_the_file_alone() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = hist_dir("unreadable");
        let path = dir.join("h");
        std::fs::write(&path, "keep1\nkeep2\n").unwrap();
        // Root can read anything, so there is no unreadable file to make.
        if std::fs::metadata(&path).unwrap().uid() == 0 {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(
            read_history(&path, 2, HISTORY_READ_MAX).is_none(),
            "an unreadable file read as empty"
        );
        assert!(
            rewrite_history(&path, 2, HISTORY_READ_MAX).is_none(),
            "an unreadable file was rewritten"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep1\nkeep2\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A readonly `HISTFILE` that nobody set still gets a working history: the
    /// default is used and the assignment that would fail is not attempted.
    #[test]
    fn a_readonly_histfile_still_gets_a_history() {
        let dir = hist_dir("readonly");
        let mut sh = crate::exec::Shell::new_for_test();
        sh.set_var("HOME", &dir.to_string_lossy()).unwrap();
        sh.set_var("HISTFILE", "placeholder").unwrap();
        // Readonly AND unset, which is what `readonly HISTFILE` in a profile
        // leaves behind.
        if let Some(v) = sh.vars.get_mut("HISTFILE") {
            v.readonly = true;
            v.value = None;
        }
        assert_eq!(history_path(&mut sh), Some(dir.join(".ash_history")));
        assert_eq!(
            sh.get_var("HISTFILE"),
            None,
            "the readonly name was written to"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `HISTFILE` is resolved once and defaulted INTO the variable, and
    /// `HISTFILESIZE` follows ash: one line at least, and `atoi`'s tolerance
    /// for what is not a number, but no ceiling.
    #[test]
    fn the_history_variables_follow_ash() {
        let dir = hist_dir("vars");
        let mut sh = crate::exec::Shell::new_for_test();
        sh.set_var("HOME", &dir.to_string_lossy()).unwrap();
        // Unset: defaulted to $HOME/.ash_history and written back, so
        // `echo $HISTFILE` names the file in use.
        assert_eq!(history_path(&mut sh), Some(dir.join(".ash_history")));
        assert_eq!(
            sh.get_var("HISTFILE").as_deref(),
            Some(&*dir.join(".ash_history").to_string_lossy())
        );
        // Set-and-empty names no file, and is not defaulted over.
        sh.set_var("HISTFILE", "").unwrap();
        assert_eq!(history_path(&mut sh), None);

        let mut s = crate::exec::Shell::new_for_test();
        assert_eq!(
            history_size(&s).get(),
            HISTORY_DEFAULT,
            "unset is the default"
        );
        s.set_var("HISTFILESIZE", "10").unwrap();
        assert_eq!(history_size(&s).get(), 10);
        s.set_var("HISTFILESIZE", "0").unwrap();
        assert_eq!(
            history_size(&s).get(),
            1,
            "zero asks for one line, not for none"
        );
        s.set_var("HISTFILESIZE", "-5").unwrap();
        assert_eq!(history_size(&s).get(), 1);
        s.set_var("HISTFILESIZE", "99999").unwrap();
        assert_eq!(
            history_size(&s).get(),
            99_999,
            "a larger number is honoured"
        );
        s.set_var("HISTFILESIZE", "50x").unwrap();
        assert_eq!(
            history_size(&s).get(),
            50,
            "atoi stops at the first non-digit"
        );
        s.set_var("HISTFILESIZE", "x").unwrap();
        assert_eq!(history_size(&s).get(), 1, "...and reads nothing as zero");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Loading keeps the LAST `max` lines, drops empty ones, and counts what
    /// the whole file held -- the count being what the trim threshold is
    /// measured against. A file that is not UTF-8 is read lossily rather than
    /// costing the operator every line in it.
    #[test]
    fn loading_keeps_the_newest_lines_and_counts_the_rest() {
        let dir = hist_dir("load");
        let path = dir.join("h");
        std::fs::write(&path, "a\n\nb\nc\n\nd\n").unwrap();
        let l = read_history(&path, 2, HISTORY_READ_MAX).unwrap();
        assert_eq!(l.kept, ["c", "d"]);
        assert_eq!(l.total, 4);
        assert_eq!(read_history(&path, 99, HISTORY_READ_MAX).unwrap().total, 4);
        // Keeping none is what a cap of none means, not keeping everything.
        assert!(read_history(&path, 0, HISTORY_READ_MAX)
            .unwrap()
            .kept
            .is_empty());
        // A missing file is an empty history; UNREADABLE is not the same
        // answer, and a trim turns on the difference.
        let l = read_history(&dir.join("nope"), 9, HISTORY_READ_MAX).unwrap();
        assert!(l.kept.is_empty() && l.total == 0);
        // Undecodable bytes become U+FFFD; the other lines are still there.
        std::fs::write(&path, b"ok\n\xff\xfe\nlast\n").unwrap();
        let l = read_history(&path, 9, HISTORY_READ_MAX).unwrap();
        assert_eq!(l.total, 3);
        assert_eq!(l.kept.first().map(String::as_str), Some("ok"));
        assert_eq!(l.kept.last().map(String::as_str), Some("last"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The LAST search prompt in a drawn transcript. `drawn` accumulates every
    /// redraw, so it holds every PREFIX of the pattern -- asserting that it
    /// `contains` one says only that it was passed through on the way, which
    /// is true whether or not the key that should have shortened it worked.
    fn last_search(drawn: &str) -> String {
        let mut pattern = String::new();
        for (i, m) in drawn.match_indices("(reverse-i-search)'") {
            let Some(rest) = drawn.get(i.saturating_add(m.len())..) else {
                continue;
            };
            if let Some((p, _)) = rest.split_once("': ") {
                pattern = p.to_string();
            }
        }
        pattern
    }

    /// Ctrl-R searches backwards as it is typed, puts the cursor ON the match,
    /// and steps to the next older one on another Ctrl-R.
    #[test]
    fn reverse_search_walks_back_through_the_matches() {
        let mut ed = Editor::new();
        for line in ["echo one", "grep alpha", "echo two", "ls -l"] {
            ed.remember(line);
        }
        // `\x12` then `ec`: the newest line containing `ec` is `echo two`.
        assert_eq!(submitted(&mut ed, b"\x12ec\r"), "echo two");
        // A second Ctrl-R steps PAST it to the older `echo one`.
        assert_eq!(submitted(&mut ed, b"\x12ec\x12\r"), "echo one");
        // ...and a third finds nothing older, so it stays where it was.
        assert_eq!(submitted(&mut ed, b"\x12ec\x12\x12\r"), "echo one");
        // The search prompt is readline's, and the cursor sits on the match:
        // `alpha` starts at column 5 of `grep alpha`, so with a two-character
        // prompt the cursor is at column 7.
        let (_, shots) = shown(&mut ed, XTERM, (80, 5), b"\x12alpha\x0c");
        assert_eq!(
            shots[6],
            ("(reverse-i-search)'alpha': grep alpha".into(), (0, 32))
        );
        assert_eq!(shots[7], ("$ grep alpha".into(), (0, 7)));
    }

    /// Backspace widens the pattern again, and a key that would match nothing
    /// is TAKEN BACK -- so what is on screen always matches something -- with
    /// a bell, since otherwise a rejected key and an ignored one look alike.
    #[test]
    fn reverse_search_takes_back_a_key_that_matches_nothing() {
        let mut ed = Editor::new();
        ed.remember("echo hello");
        ed.remember("ls -l");
        // `echo hello` has no `x`, so the `x` is dropped and `ech` stands.
        let (got, drawn) = typed(&mut ed, b"\x12echx\r", 80, true);
        assert!(
            matches!(got, Input::Line(ref t) if t == "echo hello"),
            "{got:?}"
        );
        assert!(
            drawn.contains('\x07'),
            "no bell for a key that matched nothing"
        );
        assert_eq!(last_search(&drawn), "ech", "the failed key stuck");

        // Backspace widens the pattern, and the proof is that a WIDER one
        // reaches a different line: `echo t` is on `echo two`, and backing
        // off the `t` to type `one` moves to `echo one`.
        let mut ed = Editor::new();
        ed.remember("echo one");
        ed.remember("echo two");
        assert_eq!(submitted(&mut ed, b"\x12echo t\x7fone\r"), "echo one");
        // ...and `^H` is the same key, not a control byte that ends the
        // search and then eats a character out of the recalled line.
        assert_eq!(submitted(&mut ed, b"\x12echo t\x08one\r"), "echo one");
        // The prompt ends where the pattern really is, not where it passed.
        let (_, drawn) = typed(&mut ed, b"\x12echo t\x7f\r", 80, true);
        assert_eq!(last_search(&drawn), "echo ");
    }

    /// The search starts from where the operator ALREADY IS, not from the
    /// newest line -- the other half of the rule whose exception is Ctrl-R.
    #[test]
    fn reverse_search_starts_from_where_the_operator_is() {
        let mut ed = Editor::new();
        for line in ["echo one", "grep alpha", "echo two", "ls -l"] {
            ed.remember(line);
        }
        // Three Ctrl-P's land on `grep alpha`, which is OLDER than `echo two`.
        // Searching `ec` from there must reach `echo one` behind it; a search
        // that restarted from the newest line would answer `echo two`.
        assert_eq!(submitted(&mut ed, b"\x10\x10\x10\x12ec\r"), "echo one");
    }

    /// Within a line it is the FIRST occurrence, as busybox's `strstr` is --
    /// which is what puts the cursor at the start of what was searched for.
    #[test]
    fn reverse_search_takes_the_first_match_in_the_line() {
        let mut ed = Editor::new();
        ed.remember("echo echo hi");
        // Ctrl-L ends the search without moving the cursor, so the `X` lands
        // where the match put it: at the FIRST `echo`, not the second.
        assert_eq!(submitted(&mut ed, b"\x12echo\x0cX\r"), "Xecho echo hi");
    }

    /// A byte `character` read and did not want comes BACK, for the reason
    /// `escape`'s does: a truncated multi-byte sequence must cost the
    /// character, not the keystroke after it.
    #[test]
    fn a_pushed_back_byte_is_not_lost_by_the_search() {
        let mut ed = Editor::new();
        ed.remember("echo hello");
        // `\xc3` starts a two-byte character; the `l` after it is not a
        // continuation byte, so the character is dropped and the `l` is the
        // next key -- leaving `hell`, not `hel`.
        let (got, drawn) = typed(&mut ed, b"\x12hel\xc3l\r", 80, true);
        assert!(
            matches!(got, Input::Line(ref t) if t == "echo hello"),
            "{got:?}"
        );
        assert_eq!(last_search(&drawn), "hell", "the pushed-back byte was lost");
    }

    /// The key that ends the search is DISPATCHED, not eaten: that is what
    /// makes Enter run what was found and Ctrl-A go to its start.
    #[test]
    fn the_key_that_ends_a_reverse_search_is_dispatched() {
        let mut ed = Editor::new();
        ed.remember("echo hello");
        // Ctrl-A leaves the search and moves to the start, so what is typed
        // next lands there.
        assert_eq!(submitted(&mut ed, b"\x12hello\x01X\r"), "Xecho hello");
        // Ctrl-C abandons the line, as it does anywhere else.
        assert!(matches!(
            typed(&mut ed, b"\x12hello\x03", 80, true).0,
            Input::Interrupted
        ));
        // An arrow key arrives as ESC and is re-dispatched whole, so it browses
        // rather than typing `[A` into the line.
        assert_eq!(submitted(&mut ed, b"\x12hello\x1b[A\r"), "echo hello");
        // A search that found nothing leaves the line alone.
        assert_eq!(submitted(&mut ed, b"draft\x12zz\r"), "draft");
        // ...and the real prompt is back before the line is handed over.
        let (screen, _) = shown(&mut ed, XTERM, (80, 5), b"\x12hello\r");
        assert_eq!(screen.model.borrow().text(), ["$ echo hello"]);
    }

    /// A multi-byte pattern is matched by CHARACTER and the cursor lands on a
    /// character boundary: `pos` off a boundary is an abort inside
    /// `String::insert`, and the search is the one place it comes from a
    /// string offset rather than from the two boundary walkers.
    #[test]
    fn reverse_search_handles_multibyte_patterns() {
        let mut ed = Editor::new();
        ed.remember("echo 日本語");
        ed.remember("ls");
        // `本` is at byte 8 of `echo 日本語`; typing it must leave the cursor
        // there and not inside the character before it.
        assert_eq!(submitted(&mut ed, b"\x12\xe6\x9c\xac\r"), "echo 日本語");
        let (_, drawn) = typed(&mut ed, b"\x12\xe6\x9c\xac\r", 80, true);
        assert!(drawn.contains("(reverse-i-search)'本': "), "{drawn:?}");
        // Ctrl-L ends the search without moving the cursor, and typing there
        // then inserts ON the boundary rather than aborting inside `insert`.
        // (Typing WITHOUT leaving would narrow the pattern instead: inside a
        // search every printable key is pattern text.)
        assert_eq!(
            submitted(&mut ed, b"\x12\xe6\x9c\xac\x0cX\r"),
            "echo 日X本語"
        );
        // Backspacing the pattern takes a whole CHARACTER, so it is empty
        // again rather than half of one -- and an empty pattern matches at
        // the start of the line it is already on.
        assert_eq!(
            submitted(&mut ed, b"\x12\xe6\x9c\xac\x7f\x0cq\r"),
            "qecho 日本語"
        );
    }

    /// A REBOUND interrupt or end-of-input byte ends the search too. With
    /// `ISIG` cleared the editor is what implements those two, so taking them
    /// as pattern text would be a hole in the emulation exactly where the
    /// operator had moved the key.
    #[test]
    fn a_rebound_control_byte_still_ends_a_reverse_search() {
        let mut ed = Editor::new();
        ed.remember("echo hello");
        // `stty intr x`: inside a search, `x` interrupts rather than being
        // searched for -- and `\x03` is then an ordinary byte.
        let mut src = b"\x12hellox".iter().copied();
        let mut next = || src.next();
        let mut size = || Some((80, None));
        let mut k = Keys {
            next: &mut next,
            size: &mut size,
            intr: Some(b'x'),
            eof: Some(0x04),
        };
        let mut out: Vec<u8> = Vec::new();
        let c = |_: &str| Vec::new();
        let e = |_: &str, _: &str| Vec::new();
        let got = ed.edit(
            "$ ",
            &mut k,
            &mut out,
            true,
            &complete::Source {
                admission: &crate::exec::ShellAllowance::default(),
                commands: &c,
                entries: &e,
            },
        );
        assert!(matches!(got, Input::Interrupted), "{got:?}");
    }

    /// Searching away from the line being typed parks it, so arrowing back
    /// down to it returns the draft rather than a stale one.
    #[test]
    fn a_reverse_search_parks_the_draft() {
        let mut ed = Editor::new();
        ed.remember("echo hello");
        // Type a draft, search away from it, then Down twice to come back.
        assert_eq!(submitted(&mut ed, b"mydraft\x12hello\x0e\r"), "mydraft");
    }

    #[test]
    fn the_history_is_browsed_and_the_draft_comes_back() {
        let mut ed = Editor::new();
        ed.remember("first");
        ed.remember("second");
        // Up twice reaches the older line; Down returns through the newer one to
        // the line that was being typed.
        assert_eq!(submitted(&mut ed, b"\x1b[A\r"), "second");
        assert_eq!(submitted(&mut ed, b"\x1b[A\x1b[A\r"), "first");
        assert_eq!(submitted(&mut ed, b"draft\x1b[A\x1b[B\r"), "draft");
        // Ctrl-P/Ctrl-N are the same two keys.
        assert_eq!(submitted(&mut ed, b"\x10\x10\x0e\r"), "second");
        // Past either end is a no-op rather than a wrap.
        assert_eq!(submitted(&mut ed, b"\x1b[A\x1b[A\x1b[A\x1b[A\r"), "first");
        assert_eq!(submitted(&mut ed, b"x\x1b[B\r"), "x");
        // A recalled line is edited from its end.
        assert_eq!(submitted(&mut ed, b"\x1b[A!\r"), "second!");
    }

    #[test]
    fn multibyte_characters_survive_editing() {
        let mut ed = Editor::new();
        // `pos` is a BYTE index kept on a character boundary; a wrong one is an
        // immediate panic inside `String::insert`, not a wrong answer.
        assert_eq!(submitted(&mut ed, "héllo\r".as_bytes()), "héllo");
        assert_eq!(submitted(&mut ed, "héllo\x7f\r".as_bytes()), "héll");
        assert_eq!(submitted(&mut ed, "aé\x7f\x7f\r".as_bytes()), "");
        assert_eq!(submitted(&mut ed, "日本\x1b[Dx\r".as_bytes()), "日x本");
        assert_eq!(submitted(&mut ed, "日本\x01\x04\r".as_bytes()), "本");
        // A lone continuation byte is not a character and is dropped.
        assert_eq!(submitted(&mut ed, b"a\x80b\r"), "ab");
    }

    const LONG: &str = "echo one two three four five six seven";
    /// It on a terminal of 20 columns.
    const ROWS: &str = "$ echo one two three\n four five six seven";

    /// The keys of a long line, with history above it, on every kind of
    /// terminal: each redraws all its rows and leaves nothing of the others.
    #[test]
    fn the_keys_redraw_every_row_of_a_long_line() {
        let cases: &[(&[u8], &str, (usize, usize))] = &[
            (b"", ROWS, (1, 20)),
            (b"\x01", ROWS, (0, 2)),
            (b"\x01\x05", ROWS, (1, 20)),
            (b"\x01\x1b[C", ROWS, (0, 3)),
            (b"\x02", ROWS, (1, 19)),
            (b"\x1bb\x1bb\x1bb\x1bb", ROWS, (1, 1)),
            (b"\x1bb\x1bb\x1bb\x1bb\x1bb", ROWS, (0, 15)),
            (
                b"\x7f",
                "$ echo one two three\n four five six seve",
                (1, 19),
            ),
            (
                b"\x01\x1b[3~",
                "$ cho one two three \nfour five six seven",
                (0, 2),
            ),
            (b"\x15", "$", (0, 2)),
            (b"\x01\x1bf\x0b", "$ echo", (0, 6)),
            (b"\x01\x1bf\x0b\x19", ROWS, (1, 20)),
            (b"\x17\x17", "$ echo one two three\n four five", (1, 11)),
            (
                b"\x01\x1bf wide",
                "$ echo wide one two \nthree four five six \nseven",
                (0, 11),
            ),
            // Up from a long line to a short one and back, from its middle too.
            (b"\x10", "$ ls", (0, 4)),
            (b"\x10\x0e", ROWS, (1, 20)),
            (b"\x01\x1b[A", "$ ls", (0, 4)),
            (b"\x0c", ROWS, (1, 20)),
            (
                b"\x1b[200~ and\x1b[201~",
                "$ echo one two three\n four five six seven\n and",
                (2, 4),
            ),
            (b"\x12l\x0c", "$ ls", (0, 2)),
            (b"\x12l", "(reverse-i-search)'l\n': ls", (1, 3)),
        ];
        for kind in Model::kinds() {
            for (keys, rows, cursor) in cases {
                let mut ed = hist(&["ls"]);
                let all = [LONG.as_bytes(), keys].concat();
                let (screen, shots) = shown(&mut ed, kind, (20, 6), &all);
                // Ctrl-L clears the empty row away.
                let above = if keys.contains(&b'\x0c') {
                    0
                } else {
                    above(kind)
                };
                let mut cursor = (cursor.0 + above, cursor.1);
                if cursor.1 == 20 {
                    cursor = (cursor.0 + 1, 0);
                }
                let last = shots.last().unwrap();
                let trimmed: Vec<&str> = rows.lines().map(str::trim_end).collect();
                let rows = "\n".repeat(above) + &trimmed.join("\n");
                assert_eq!(last, &(rows, cursor), "{kind:?} {keys:?}");
                let writes = &screen.writes;
                assert!(writes.iter().all(|n| *n <= 1), "{keys:?} {writes:?}");
                assert_eq!(screen.model.borrow().clamped, 0);
            }
        }
    }

    /// Whatever ends the line, what comes next is below all of it, and the
    /// line can be copied as it was typed.
    #[test]
    fn the_end_of_a_long_line_is_below_it() {
        for kind in Model::kinds() {
            // Ended with the cursor in the first row.
            for (key, after) in [(&b"\r"[..], ""), (b"\x03", "^C"), (b"", "")] {
                let mut ed = Editor::new();
                let keys = [LONG.as_bytes(), b"!\x01", key].concat();
                let (screen, _) = shown(&mut ed, kind, (20, 6), &keys);
                let mut model = screen.model.borrow_mut();
                if key == b"\r" {
                    model.feed("\n");
                }
                let above = above(kind);
                assert_eq!(model.cursor(), (above + 3, 0), "{kind:?} {key:?}");
                let rows = "\n".repeat(above) + ROWS;
                assert_eq!(model.text().join("\n"), format!("{rows}\n!{after}"));
                // The empty row can be joined to it, as output would be.
                let line = model.copied(above + 2);
                assert_eq!(line.trim_start(), format!("$ {LONG}!{after}"));
            }
        }
    }

    #[test]
    fn input_that_ends_in_a_paste_ends_below_the_line() {
        let keys = [LONG.as_bytes(), b"\x01\x1b[200~ab"].concat();
        let (screen, _) = shown(&mut Editor::new(), XTERM, (20, 6), &keys);
        assert!(matches!(screen.got, Input::Eof));
        let model = screen.model.borrow();
        assert_eq!(model.text().join("\n"), ROWS);
        assert_eq!(model.cursor(), (2, 0));
    }

    /// Neither a dumb terminal nor one of unknown width gets several rows.
    #[test]
    fn a_line_kept_on_one_row_is_left_whole_when_the_read_ends() {
        for (term, width) in [(Some("dumb"), 80), (None, 0)] {
            for (keys, row) in [
                (b"echo hi\x01\x03".as_slice(), "$ echo hi^C"),
                (b"echo hi\x12ec", "$ echo hi"),
            ] {
                let mut ed = Editor::new();
                ed.set_terminal(term);
                let (_, out) = typed(&mut ed, keys, width, true);
                let mut model = Model::new(XTERM, 80, 6);
                model.feed(&out);
                assert_eq!((model.row_text(0).as_str(), model.cursor()), (row, (1, 0)));
            }
        }
    }

    #[test]
    fn a_completion_list_goes_below_a_long_line() {
        let c = |_: &str| Vec::new();
        let e = |_: &str, p: &str| {
            [
                ("seven-up".to_string(), false),
                ("seventy".to_string(), false),
            ]
            .into_iter()
            .filter(|(n, _)| n.starts_with(p))
            .collect()
        };
        let comp = complete::Source {
            admission: &crate::exec::ShellAllowance::default(),
            commands: &c,
            entries: &e,
        };
        for kind in Model::kinds() {
            let mut ed = Editor::new();
            let keys = [LONG.as_bytes(), b"\t\t\t"].concat();
            let (screen, shots) = shown_as(
                &mut ed,
                kind,
                (20, 9),
                "a\n$ ",
                &keys,
                &comp,
                &mut |_, _| {},
            );
            let (rows, cursor) = shots.last().unwrap();
            let above = above(kind);
            let mut lines = vec![""; above];
            lines.push("a");
            lines.extend(ROWS.lines());
            lines.extend(["seven-up  seventy", "a"]);
            lines.extend(ROWS.lines());
            assert_eq!(rows, &lines.join("\n"), "{kind:?}");
            assert_eq!(*cursor, (above + 7, 0));
            assert!(screen.writes.iter().all(|n| *n <= 1));
        }
    }

    /// Resized between two keys, the next one draws the line for the new size.
    #[test]
    fn a_resize_is_seen_at_the_next_key() {
        let c = |_: &str| Vec::new();
        let e = |_: &str, _: &str| Vec::new();
        let comp = complete::Source {
            admission: &crate::exec::ShellAllowance::default(),
            commands: &c,
            entries: &e,
        };
        for reflow in [false, true] {
            let kind = Kind { reflow, ..XTERM };
            let mut ed = Editor::new();
            let keys = [LONG.as_bytes(), b"!"].concat();
            let (_, shots) = shown_as(
                &mut ed,
                kind,
                (30, 8),
                "$ ",
                &keys,
                &comp,
                &mut |key, model| {
                    if key == LONG.len() {
                        model.resize(20, 8);
                    }
                },
            );
            let (rows, _) = shots.last().unwrap();
            assert!(rows.ends_with(&format!("{ROWS}\n!")), "{reflow} {rows}");
        }
    }
    #[test]
    fn no_keystroke_sequence_panics_the_editor() {
        // The reviewer's fuzz, made to ride the gate: the dispatch is where the
        // boundary invariant lives, so the property worth pinning is that
        // nothing typed can break it. A linear congruential generator rather
        // than a dependency, seeded fixed so a failure reproduces.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rand = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as u32
        };
        let mut ed = Editor::new();
        for width in [0u16, 1, 2, 3, 5, 20, 80] {
            for _ in 0..100 {
                let n = 1 + rand() % 64;
                let mut keys: Vec<u8> = (0..n)
                    .map(|_| match rand() % 8 {
                        // Control bytes and the editing keys, oversampled.
                        0..=3 => (rand() % 0x20) as u8,
                        // Escape sequences, whole and truncated.
                        4 => b'\x1b',
                        5 => b'[',
                        // Anything at all, including invalid UTF-8.
                        _ => (rand() % 0x100) as u8,
                    })
                    .collect();
                keys.push(b'\r');
                let got = if width == 0 {
                    typed(&mut ed, &keys, width, true).0
                } else {
                    let size = (usize::from(width), 40);
                    let (screen, _) = shown(&mut ed, XTERM, size, &keys);
                    let model = screen.model.borrow();
                    assert_eq!(model.clamped, 0, "{keys:?}");
                    // Narrower ones have rows of the search off the screen.
                    let fits = width >= 5;
                    if let (true, Input::Line(text)) = (fits, &screen.got) {
                        // Whatever was typed, what is left is the line as it
                        // would be drawn at once.
                        let (at_once, _) = shown(&mut Editor::new(), XTERM, size, b"");
                        let mut fresh = at_once.model.borrow_mut();
                        let mut painter = Painter::default();
                        let any = crate::allocation::Alloc::UNLIMITED;
                        fresh.feed("\x1b[H\x1b[2J");
                        painter.paint(&any, fresh.terminal(), "$ ", text, text.len());
                        painter.finish(&any, fresh.terminal(), "$ ", text, true);
                        painter.flush(|frame| fresh.feed(frame));
                        let row = |model: &Model| model.copied(model.cursor().0);
                        assert_eq!(row(&model), row(&fresh), "{keys:?}");
                    }
                    drop(model);
                    screen.got
                };
                if let Input::Line(text) = got {
                    ed.remember(&text);
                }
            }
        }
    }
}
