//! What a key or a signal does to a job, by who runs it, how it came to the
//! front, what it and the prompt do with the signal, and what it is doing. The
//! answers are in `matrix.txt`, whose head says how to read them.
//!
//! And what a line makes of jobs that have changed since the prompt, in `lines.txt`.

use super::{
    let_on, started, Fixture, INTERRUPT, PASTE_MARKS_OFF, PASTE_MARKS_ON, PATIENCE, SUSPEND,
};
use std::io::Write as _;
use std::time::Duration;

const TABLE: &str = include_str!("matrix.txt");
const LINES: &str = include_str!("lines.txt");

/// Longer than any wait of the shell that only a clock ends.
const QUIET: Duration = Duration::from_millis(120);

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

struct Case<'a> {
    who: &'a str,
    front: &'a str,
    prompt: &'a str,
    job: &'a str,
    doing: &'a str,
    event: &'a str,
}

impl<'a> Case<'a> {
    fn parse(words: &'a str) -> Option<Self> {
        let mut words = words.split_whitespace();
        Some(Self {
            who: words.next()?,
            front: words.next()?,
            prompt: words.next()?,
            job: words.next()?,
            doing: words.next()?,
            event: words.next()?,
        })
    }

    /// `int0`, `intc` and `int-` are an ignore, a command and the default.
    fn trap(word: &str) -> String {
        for (last, action) in [('0', "''"), ('c', ":"), ('-', "-")] {
            if let Some(signal) = word.strip_suffix(last) {
                return format!("trap {action} {}; ", signal.to_uppercase());
            }
        }
        String::new()
    }

    fn body(&self) -> Outcome<String> {
        let act = match self.doing {
            "reads" => "read x < /dev/tty; echo got=$x",
            "waits" => "read x <&9; echo got=$x",
            "last" => "read x <&9",
            "runs" => "./child ran",
            other => return Err(other.into()),
        };
        let trap = Self::trap(self.job);
        let end = match self.doing {
            "last" => "",
            _ => "; echo end=$?",
        };
        Ok(format!("{trap}echo REA\"\"DY >&2; {act}{end}"))
    }

    fn line(&self) -> Outcome<String> {
        let body = self.body()?;
        let job = match self.who {
            "program" => "./child body".to_owned(),
            "subshell" => format!("( {body} )"),
            "list" => format!("{{ {body}; }}"),
            "first" => format!("{{ {body}; }} | cat"),
            "last" => format!(": | {{ {body}; }}"),
            "sub-prog" => "( ./child body )".to_owned(),
            "first-prog" => "./child body | cat".to_owned(),
            "last-prog" => ": | ./child body".to_owned(),
            "sub-then" => "( ./child body; : )".to_owned(),
            "first-then" => "{ ./child body; :; } | cat".to_owned(),
            "subst" => format!("echo \"$( {body} )\""),
            "own-amp" => "echo \"$( ./child body & )\"".to_owned(),
            "sub-amp" => "( ./child body & wait )".to_owned(),
            "sub-amps" => format!("( {{ {body}; }} & wait )"),
            "first-amp" => "{ ./child body & wait; } | cat".to_owned(),
            "last-amp" => ": | { ./child body & wait; }".to_owned(),
            "subst-amp" => "( echo \"$( ./child body & )\" )".to_owned(),
            "amp-amp" => "( ( ./child body & wait ) & wait )".to_owned(),
            "sub-sub" => format!("( ( {body} ) )"),
            "sub-pipe" => "( ./child body | cat )".to_owned(),
            "sub-subst" => format!("( echo \"$( {body} )\" )"),
            "sub-proc" => "( cat <( ./child body ) )".to_owned(),
            "proc" => "cat <( ./child body )".to_owned(),
            other => return Err(other.into()),
        };
        Ok(match self.front {
            "&fg" => format!("{job} & fg"),
            "back" if self.event == "kill" => format!("{job} & kill %1"),
            "later" | "back" => format!("{job} &"),
            _ => job,
        })
    }
}

/// A shell in the middle of a case, and what it has said, in the table's words.
struct Run<'a> {
    case: &'a Case<'a>,
    shell: Fixture,
    hold: std::path::PathBuf,
    said: Vec<String>,
    prompts: bool,
}

impl Run<'_> {
    /// What was shown by the time that nothing more happens.
    fn shown(&mut self) -> Outcome<Vec<u8>> {
        let mut shown = Vec::new();
        loop {
            self.shell.at_rest()?;
            let mut more = self.shell.transcript.within(QUIET);
            if more.is_empty() {
                // What the clock woke may have yet to run on a busy machine.
                self.shell.at_rest()?;
                more = self.shell.transcript.within(Duration::ZERO);
            }
            if more.is_empty() {
                return Ok(shown);
            }
            shown.extend(more);
        }
    }

    /// Wait until nothing more happens, take in what was shown, and answer
    /// whether the shell prompts.
    fn settle(&mut self) -> Outcome<bool> {
        let shown = self.shown()?;
        let last = |mark: &[u8]| shown.windows(mark.len()).rposition(|it| it == mark);
        let (on, off) = (last(PASTE_MARKS_ON), last(PASTE_MARKS_OFF));
        if on != off {
            self.prompts = on > off;
        }
        let shown = String::from_utf8_lossy(&shown);
        for word in shown.split(|it: char| it.is_whitespace() || it.is_control()) {
            // The driver shows the key where the shell goes on.
            let word = word.trim_start_matches("^C").trim_start_matches("^Z");
            let known = ["got=", "end=", "rest=", "ran", "more", "?"];
            let typed = word.contains(['\'', '$', ';', '"']) || word == "end=";
            if known.iter().any(|it| word.starts_with(it)) && !typed {
                self.said.push(word.to_owned());
            }
        }
        if self.prompts && self.shell.front()? != self.shell.session.0.id().to_string() {
            self.said.push("no-terminal".to_owned());
        }
        Ok(self.prompts)
    }

    /// Paste `lines`: what is typed is drawn again for each key.
    fn paste(&mut self, lines: &str) -> Outcome<bool> {
        let master = &mut self.shell.terminal.master();
        write!(master, "\x1b[200~{lines}\n\x1b[201~")?;
        self.settle()
    }

    /// Have the shell run `line` and prompt again.
    fn prompt(&mut self, line: &str) -> Outcome<()> {
        if self.paste(line)? {
            Ok(())
        } else {
            Err(format!("`{line}` hangs after {:?}", self.said).into())
        }
    }

    /// Let the job have what it waits for. It is to end now.
    fn go_on(&mut self) -> Outcome<()> {
        if self.case.doing == "reads" {
            self.shell.say("typed")?;
        } else {
            let_on(&self.hold)?;
        }
        if self.settle()? {
            Ok(())
        } else {
            Err(format!("hangs after {:?}", self.said).into())
        }
    }

    /// The status, and whether the job is still there.
    fn state(&mut self) -> Outcome<bool> {
        self.prompt("echo \"?\"$?")?;
        let listed = self.shell.directory.path().join("listed");
        self.prompt("jobs > listed")?;
        let listed = std::fs::read_to_string(listed)?;
        for state in ["Stopped", "Running"] {
            if listed.contains(state) {
                self.said.push(state.to_owned());
            }
        }
        Ok(listed.contains("Stopped"))
    }

    fn answer(mut self) -> Outcome<String> {
        let Case {
            front,
            event,
            doing,
            ..
        } = *self.case;
        let own = self.case.prompt.split('+').find(|it| !inherited(it));
        let trap = own.map(Case::trap).unwrap_or_default();
        self.prompt(&format!("exec 9<> hold; {trap}:"))?;
        let mut line = self.case.line()?;
        if matches!(front, "later" | "back") {
            self.prompt(&line)?;
            line = "fg".to_owned();
        }
        if front == "back" {
            match event {
                "STOP+kill" => self.prompt("kill -STOP %1; kill %1")?,
                "kill" => {}
                _ if event.starts_with("STOP-") => {
                    self.prompt("kill -STOP %1")?;
                    if event != "STOP-bg" {
                        // It is there when the job goes on.
                        let_on(&self.hold)?;
                    }
                    self.settle()?;
                }
                // One that reads the terminal has stopped by itself.
                _ if doing != "reads" => self.go_on()?,
                _ => {}
            }
        } else {
            // What follows it on the line, and in the paste.
            if self.paste(&format!("{line}; echo re''st=$?\necho mo''re"))? {
                return Err(format!("does not start: {:?}", self.said).into());
            }
            match event {
                "^C" => self.shell.terminal.master().write_all(INTERRUPT)?,
                "^Z-fg" | "^Z-bg" | "^Z-kill" | "^Z-exit" => {
                    self.shell.terminal.master().write_all(SUSPEND)?;
                }
                "TERM" | "KILL" | "TTIN" | "TTOU" => {
                    let group = self.shell.leader()?;
                    let sent = std::process::Command::new("/bin/sh")
                        .args(["-c", &format!("kill -{event} -{group}")])
                        .status()?;
                    if !sent.success() {
                        return Err("kill".into());
                    }
                }
                _ => {}
            }
            if event == "end" {
                self.go_on()?;
            } else if !self.settle()? {
                self.said.push("on".to_owned());
                self.go_on()?;
            }
        }
        for resume in [if event.ends_with("-bg") { "bg" } else { "fg" }, "fg"] {
            if !self.state()? {
                break;
            }
            if event.ends_with("-kill") || event.ends_with("-exit") {
                self.end()?;
                break;
            }
            self.said.push(format!("/{resume}"));
            let prompts = self.paste(&format!("{resume}; echo re''st=$?"))?;
            if !prompts || resume == "bg" && doing != "reads" {
                self.go_on()?;
            }
        }
        self.settle()?;
        let left = self.left()?;
        if !left.is_empty() {
            self.said.push(format!("left={left}"));
            // It is to end with the case.
            if doing != "reads" {
                let_on(&self.hold)?;
                self.settle()?;
                if !self.left()?.is_empty() {
                    self.said.push("stuck".to_owned());
                }
            }
        }
        Ok(self.said.join(" "))
    }

    /// The states of the processes that are still there. The leader of a group is
    /// td-sh's own affair as long as anything else is in it.
    fn left(&self) -> Outcome<String> {
        let all = self.shell.session()?;
        let leads = |pid: &str| {
            let words = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            words.starts_with(b"td-sh-holder\0")
        };
        let alone = |it: &(String, String, String)| {
            !all.iter().any(|other| other.0 != it.0 && other.2 == it.2)
        };
        let left = all.iter().filter(|it| !leads(&it.0) || alone(it));
        let mut left: Vec<&str> = left.map(|it| it.1.as_str()).collect();
        left.sort_unstable();
        Ok(left.concat())
    }

    /// End the stopped job with `kill`, or leave it.
    fn end(&mut self) -> Outcome<()> {
        if self.case.event.ends_with("-kill") {
            self.said.push("/kill".to_owned());
            self.prompt("kill %1")?;
            self.state()?;
            return Ok(());
        }
        self.said.push("/exit".to_owned());
        // The first one may only warn.
        if self.paste("exit")? {
            self.shell.say("exit")?;
        }
        let limit = std::time::Instant::now() + PATIENCE;
        self.prompts = false;
        while self.shell.session.0.try_wait()?.is_none() {
            if std::time::Instant::now() > limit {
                return Err("the shell does not leave".into());
            }
            std::thread::yield_now();
        }
        Ok(())
    }
}

/// The words of a line of `table`, and the answer it expects.
fn lines(table: &'static str) -> impl Iterator<Item = (&'static str, &'static str)> {
    table
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once(" = "))
        .map(|(case, answer)| {
            let answer = answer.split_once(" ! ").map_or(answer, |it| it.0);
            (case.trim(), answer.trim())
        })
}

/// Whether a prompt's trap is one that the shell is started with.
fn inherited(trap: &str) -> bool {
    trap.starts_with(char::is_uppercase)
}

fn answer(words: &str) -> Outcome<String> {
    let case = Case::parse(words).ok_or("six words name a case")?;
    let from = case.prompt.split('+').find(|it| inherited(it));
    let setup = from.map(Case::trap).unwrap_or_default();
    let shell = started(&format!("{setup}:"), "exec ./child")?;
    std::fs::write(shell.directory.path().join("ran"), "read x <&9; echo ran\n")?;
    std::fs::write(shell.directory.path().join("body"), case.body()?)?;
    let run = Run {
        case: &case,
        hold: shell.fifo("hold")?,
        shell,
        said: Vec::new(),
        prompts: true,
    };
    run.answer()
}

/// Defines `is PID S`, which waits until the process is in state S, or no more.
const IS: &str =
    "is() { while read -r _ _ s _ < /proc/$1/stat && [ $s != $2 ]; do :; done 2> /dev/null; }";

/// Ctrl-D.
const END: &[u8] = &[0x04];

/// What the typed `lines` show of the jobs.
fn typed(lines: &str) -> Outcome<String> {
    let case = Case::parse("- - - - - -").ok_or("six words name a case")?;
    let shell = started(":", "exec ./child")?;
    let mut run = Run {
        case: &case,
        hold: shell.fifo("hold")?,
        shell,
        said: Vec::new(),
        prompts: true,
    };
    super::executable(&run.shell, "bad", b"#!/none\n", 0o755)?;
    run.enter(IS)?;
    let mut lines: Vec<String> = lines.split(" / ").map(|it| it.trim().to_owned()).collect();
    let leaves = |line: &&mut String| line.contains("exit") || line.as_str() == "^D";
    if let Some(last) = lines.last_mut().filter(|line| !leaves(line)) {
        last.push_str("; echo \"?\"$?");
        lines.extend([":".to_owned(), "jobs".to_owned()]);
    }
    for line in lines {
        run.enter(&line)?;
        if run.shell.session.0.try_wait()?.is_some() {
            run.said.push("left".to_owned());
            break;
        }
    }
    Ok(run.said.join(" "))
}

impl Run<'_> {
    /// Type `line`, or the key it names, and take in what that shows of the jobs.
    fn enter(&mut self, line: &str) -> Outcome<()> {
        let mut master = self.shell.terminal.master();
        match line {
            "^C" => master.write_all(INTERRUPT)?,
            "^D" => master.write_all(END)?,
            "^Z" => master.write_all(SUSPEND)?,
            line => self.shell.say(line)?,
        }
        let shown = self.shown()?;
        let shown = String::from_utf8_lossy(&shown);
        for line in shown.split(['\r', '\n']) {
            if line.contains("There are stopped jobs.") {
                self.said.push("refused".to_owned());
            } else if line.starts_with('?') {
                self.said.push(line.to_owned());
            } else if let Some((number, rest)) =
                line.strip_prefix('[').and_then(|it| it.split_once(']'))
            {
                let (mark, state) = rest.split_at_checked(1).unwrap_or_default();
                let state = state.split_whitespace().next().unwrap_or_default();
                // One that starts has its PID there.
                if state.starts_with(char::is_alphabetic) {
                    self.said.push(format!("{number}{mark}{state}"));
                }
            }
        }
        Ok(())
    }
}

#[test]
fn a_key_does_to_each_job_what_the_table_says() {
    check(TABLE, answer);
}

#[test]
fn a_line_finds_the_jobs_as_they_are() {
    check(LINES, typed);
}

/// Hold `answer` against each line of `table`.
fn check(table: &'static str, answer: fn(&str) -> Outcome<String>) {
    let next = std::sync::Mutex::new(lines(table));
    let wrong = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..12 {
            scope.spawn(|| loop {
                let line = next.lock().ok().and_then(|mut lines| lines.next());
                let Some((case, expected)) = line else {
                    return;
                };
                let answer = std::panic::catch_unwind(|| answer(case).map_err(|e| e.to_string()));
                let answer = match answer {
                    Ok(Ok(answer)) => answer,
                    Ok(Err(e)) => e,
                    Err(_) => "panicked".to_owned(),
                };
                if let (true, Ok(mut wrong)) = (answer != expected, wrong.lock()) {
                    wrong.push(format!("{case}\n  is   {answer}\n  not  {expected}"));
                }
            });
        }
    });
    let wrong = wrong.into_inner().unwrap_or_default();
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
