//! Types into the installed system's serial login shell: once a boot has
//! reached its marker and the greeter has logged the primary account in on
//! ttyS0, each step sends one command line and waits for the one report
//! line it prints, at the start of a line of its own. Neither the command's
//! echo nor the line editor's redraws, which begin with a carriage return,
//! start a line with its report: the command spells the report's newline
//! as `\n`, so the report begins a line only when printf runs.

use std::time::{Duration, Instant};

/// How long the greeter and then every step may take after the marker.
pub(super) const SHELL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SlotAction {
    Attach,
    Detach,
}

/// Issue the optional slot event once, then type the line and verify its report.
pub(super) struct ShellStep {
    pub(super) command: String,
    pub(super) report: String,
    pub(super) accepts: Box<dyn Fn(&str) -> bool>,
    pub(super) slot: Option<SlotAction>,
}

/// The lines `console` has finished: a read can end inside a line whose
/// rest is still on its way.
fn complete_lines(console: &str) -> impl Iterator<Item = &str> {
    let end = console.rfind('\n').map_or(0, |at| at + 1);
    console
        .get(..end)
        .unwrap_or_default()
        .lines()
        .map(str::trim_end)
}

/// Whether `console` has answered a step: its report lines' payloads, of
/// which there must be at most one, and that one accepted.
fn answered(step: &ShellStep, console: &str) -> Result<bool, String> {
    let prefix = format!("{} ", step.report);
    let reports: Vec<_> = complete_lines(console)
        .filter(|line| super::reports_marker(line, &step.report) || line.starts_with(&prefix))
        .collect();
    match reports.as_slice() {
        [] => Ok(false),
        [line] => match line.strip_prefix(&prefix) {
            Some(payload) if (step.accepts)(payload) => Ok(true),
            _ => Err(format!("the serial shell reported {line:?}")),
        },
        _ => Err(format!("the serial shell reported {reports:?}, not once")),
    }
}

/// Runs the steps in order once the boot is ready for them.
pub(super) struct SerialShell<'a> {
    steps: &'a [ShellStep],
    next: usize,
    sent: bool,
    pub(super) until: Option<Instant>,
}

impl<'a> SerialShell<'a> {
    pub(super) fn new(steps: &'a [ShellStep]) -> Self {
        Self {
            steps,
            next: 0,
            sent: false,
            until: None,
        }
    }

    pub(super) fn done(&self) -> bool {
        self.next >= self.steps.len()
    }
    pub(super) fn poll_with(
        &mut self,
        send: &mut dyn FnMut(&str) -> Result<(), String>,
        change_slot: &mut dyn FnMut(SlotAction) -> Result<(), String>,
        target: bool,
        greeter: bool,
        console: &[u8],
    ) -> Result<(), String> {
        if self.done() || !target {
            return Ok(());
        }
        let now = Instant::now();
        let until = match self.until {
            Some(until) => until,
            None => {
                let until = now
                    .checked_add(SHELL_TIMEOUT)
                    .ok_or("shell deadline overflow")?;
                self.until = Some(until);
                until
            }
        };
        if !greeter {
            if now >= until {
                return Err(format!(
                    "the greeter did not log the account in on ttyS0 within {}s of the marker",
                    SHELL_TIMEOUT.as_secs()
                ));
            }
            return Ok(());
        }
        let Some(step) = self.steps.get(self.next) else {
            return Ok(());
        };
        if !self.sent {
            if let Some(action) = step.slot {
                change_slot(action).map_err(|error| {
                    format!("could not apply the {} step's change: {error}", step.report)
                })?;
            }
            send(&step.command)?;
            self.sent = true;
        }
        if answered(step, &String::from_utf8_lossy(console))? {
            self.next += 1;
            self.sent = false;
        } else if now >= until {
            return Err(format!(
                "the serial shell did not report {} within {}s of the marker",
                step.report,
                SHELL_TIMEOUT.as_secs()
            ));
        }
        Ok(())
    }

    /// Every step's report judged again on the console the boot ended
    /// with, so a report printed after its step was accepted still counts.
    pub(super) fn verify(&self, console: &str) -> Result<(), String> {
        for step in self.steps {
            if !answered(step, console)? {
                return Err(format!("the serial shell's {} report is gone", step.report));
            }
        }
        Ok(())
    }
}

/// One answer typed at a console prompt that prints no newline of its
/// own, such as td-init's secret-line: `reply` and a newline, once
/// `prompt` appears after the previous answer's prompt. The reply is
/// zeroed on drop, since it may be a recovery key.
pub(super) struct ConsoleAnswer {
    pub(super) prompt: &'static str,
    pub(super) reply: Vec<u8>,
}

impl Drop for ConsoleAnswer {
    fn drop(&mut self) {
        self.reply.fill(0);
        std::hint::black_box(&self.reply);
    }
}

/// The answers one boot types, in order, the console text that ends the
/// boot unanswered (a prompt that never comes must not wait out the boot's
/// whole deadline), and where they are typed. Prompts are read from the
/// serial console either way.
pub(super) struct ConsoleAnswers<'a> {
    pub(super) answers: &'a [ConsoleAnswer],
    pub(super) refusal: &'a str,
    pub(super) line: AnswerLine,
}

/// Where a boot's console answers are typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AnswerLine {
    /// On the serial line, through its socket.
    Serial,
    /// On the VT, as scan codes through td-vmm's PS/2 keyboard socket;
    /// nothing is typed on the serial line.
    Vt,
}

/// Types `ConsoleAnswers` as their prompts arrive. Positions are offsets
/// into the boot loop's console buffer, which drops its head only past
/// `cap` bytes: a buffer that full before the last answer refuses rather
/// than misplace a prompt.
pub(super) struct ConsoleResponder<'a> {
    answers: &'a ConsoleAnswers<'a>,
    next: usize,
    from: usize,
    cap: usize,
}

impl<'a> ConsoleResponder<'a> {
    pub(super) fn new(answers: &'a ConsoleAnswers<'a>, cap: usize) -> Self {
        Self {
            answers,
            next: 0,
            from: 0,
            cap,
        }
    }

    pub(super) fn done(&self) -> bool {
        self.next >= self.answers.answers.len()
    }

    /// The answer due on `console`, with the offset just past its prompt.
    fn due(&self, console: &[u8]) -> Result<Option<(&'a ConsoleAnswer, usize)>, String> {
        let pending = self.answers.answers.get(self.next);
        if pending.is_some() && console.len() >= self.cap {
            return Err(format!(
                "the console filled its {}-byte buffer before prompt {} of {} was answered",
                self.cap,
                self.next + 1,
                self.answers.answers.len()
            ));
        }
        let rest = console.get(self.from..).unwrap_or_default();
        let found = |needle: &[u8]| rest.windows(needle.len()).position(|w| w == needle);
        if let Some(answer) = pending {
            if let Some(at) = found(answer.prompt.as_bytes()) {
                return Ok(Some((answer, self.from + at + answer.prompt.len())));
            }
        }
        // After the last answer too: what refuses the boot then is as final.
        if found(self.answers.refusal.as_bytes()).is_some() {
            return Err(format!(
                "the console reported {:?} after {} of its {} answers",
                self.answers.refusal,
                self.next,
                self.answers.answers.len()
            ));
        }
        Ok(None)
    }

    /// Types the answer due on `console`, if any, through `type_line`,
    /// which types it and then the end of the line.
    pub(super) fn poll(
        &mut self,
        type_line: &mut dyn FnMut(&[u8]) -> Result<(), String>,
        console: &[u8],
    ) -> Result<(), String> {
        if let Some((answer, end)) = self.due(console)? {
            type_line(&answer.reply)?;
            self.next += 1;
            self.from = end;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each answer waits for its own prompt after the previous one's, and
    /// the refusal before a prompt ends the boot.
    #[test]
    fn answers_follow_their_prompts_in_order() {
        let answers = [
            ConsoleAnswer {
                prompt: "key: ",
                reply: b"1".to_vec(),
            },
            ConsoleAnswer {
                prompt: "key: ",
                reply: b"2".to_vec(),
            },
            ConsoleAnswer {
                prompt: "word: ",
                reply: b"3".to_vec(),
            },
        ];
        let plan = ConsoleAnswers {
            answers: &answers,
            refusal: "halted",
            line: AnswerLine::Serial,
        };
        let mut responder = ConsoleResponder::new(&plan, 1024);
        let mut take = |console: &str| -> Result<Option<Vec<u8>>, String> {
            match responder.due(console.as_bytes())? {
                Some((answer, end)) => {
                    let reply = answer.reply.clone();
                    responder.next += 1;
                    responder.from = end;
                    Ok(Some(reply))
                }
                None => Ok(None),
            }
        };
        assert_eq!(take("boot\nke").unwrap(), None);
        assert_eq!(take("boot\nkey: ").unwrap(), Some(b"1".to_vec()));
        // The same prompt again is not yet there.
        assert_eq!(take("boot\nkey: \nwrong\n").unwrap(), None);
        assert_eq!(
            take("boot\nkey: \nwrong\nkey: ").unwrap(),
            Some(b"2".to_vec())
        );
        assert!(take("boot\nkey: \nwrong\nkey: \nhalted\n").is_err());
        assert_eq!(
            take("boot\nkey: \nwrong\nkey: \nok\nword: ").unwrap(),
            Some(b"3".to_vec())
        );
        assert_eq!(take("anything").unwrap(), None);
        // A refusal after the last answer still ends the boot.
        assert!(take("boot\nkey: \nwrong\nkey: \nok\nword: \nhalted\n").is_err());
        assert!(responder.done());
        // With no answers, the refusal alone.
        let none = ConsoleAnswers {
            answers: &[],
            refusal: "key: ",
            line: AnswerLine::Serial,
        };
        let unattended = ConsoleResponder::new(&none, 1024);
        assert!(unattended.done());
        assert!(unattended.due(b"booting\n").unwrap().is_none());
        assert!(unattended.due(b"booting\nkey: ").is_err());
        let mut full = ConsoleResponder::new(&plan, 8);
        assert!(full.due(b"12345678").is_err());
        full.next = answers.len();
        assert!(full.due(b"12345678").unwrap().is_none());
    }

    /// The step still awaited.
    fn awaiting<'s>(shell: &'s SerialShell<'_>) -> Option<&'s str> {
        shell.steps.get(shell.next).map(|step| step.report.as_str())
    }

    fn step(command: &str, report: &str, payload: &'static str) -> ShellStep {
        ShellStep {
            command: command.into(),
            report: report.into(),
            accepts: Box::new(move |seen| seen == payload),
            slot: None,
        }
    }

    /// A step is answered by its one finished report line, at a line's
    /// start, however the console's reads split it.
    #[test]
    fn a_step_is_answered_by_its_one_finished_report() {
        let home = step("", "TD-SESSION-HOME-1", "dana /var/home/dana Asia/Tokyo");
        let echo = "\rdana@td-wizard:~$ printf '\\nTD-SESSION-HOME-1 %s\\n' x\n";
        assert_eq!(answered(&home, echo), Ok(false));
        let report = "TD-SESSION-HOME-1 dana /var/home/dana Asia/Tokyo\r\n";
        let whole = format!("{echo}{report}");
        for end in echo.len()..whole.len() {
            assert_eq!(answered(&home, &whole[..end]), Ok(false), "{end}");
        }
        assert_eq!(answered(&home, &whole), Ok(true));
        for wrong in [
            "TD-SESSION-HOME-1 dana /home/dana Asia/Tokyo\n",
            "TD-SESSION-HOME-1\n",
            "TD-SESSION-HOME-1 tester /var/home/tester Asia/Tokyo\n",
        ] {
            assert!(
                answered(&home, &format!("{echo}{wrong}")).is_err(),
                "{wrong}"
            );
        }
        assert!(answered(&home, &format!("{report}{report}")).is_err());
        // Another step's report is not this one's, however it begins.
        for other in [
            "TD-SESSION-HOME-2 nonce 256 .\n",
            "TD-SESSION-HOME-10 dana /var/home/dana Asia/Tokyo\n",
            "TD-SESSION-HOME-1dana /var/home/dana Asia/Tokyo\n",
        ] {
            assert_eq!(answered(&home, other), Ok(false), "{other}");
        }
    }

    /// Each command is typed once, after the marker and the greeter, the
    /// next only once the last is answered; the deadline runs from the
    /// marker; and the finished console is judged again.
    #[test]
    fn steps_are_typed_in_order_and_judged_again_at_the_end() {
        let typed = std::cell::RefCell::new(Vec::new());
        let mut send = |line: &str| {
            typed.borrow_mut().push(String::from(line));
            Ok(())
        };
        let mut no_slot = |_| Err(String::from("no step here changes the machine"));
        let steps = [step("one", "A-1", "x"), step("two", "A-2", "y")];
        let mut shell = SerialShell::new(&steps);
        shell
            .poll_with(&mut send, &mut no_slot, false, true, b"")
            .unwrap();
        assert!(shell.until.is_none());
        shell
            .poll_with(&mut send, &mut no_slot, true, false, b"")
            .unwrap();
        assert!(shell.until.is_some());
        assert!(typed.borrow().is_empty());
        shell
            .poll_with(&mut send, &mut no_slot, true, true, b"")
            .unwrap();
        shell
            .poll_with(&mut send, &mut no_slot, true, true, b"A-1 x")
            .unwrap();
        assert_eq!(*typed.borrow(), ["one"]);
        assert_eq!(awaiting(&shell), Some("A-1"));
        shell
            .poll_with(&mut send, &mut no_slot, true, true, b"A-1 x\n")
            .unwrap();
        assert_eq!(awaiting(&shell), Some("A-2"));
        shell
            .poll_with(&mut send, &mut no_slot, true, true, b"A-1 x\nA-2 y")
            .unwrap();
        assert_eq!(*typed.borrow(), ["one", "two"]);
        assert!(!shell.done());
        shell
            .poll_with(&mut send, &mut no_slot, true, true, b"A-1 x\nA-2 y\n")
            .unwrap();
        assert!(shell.done());
        assert_eq!(typed.borrow().len(), 2);
        assert!(shell.verify("A-1 x\nA-2 y\n").is_ok());
        assert!(shell.verify("A-1 x\nA-2 y\nA-1 x\n").is_err());
        assert!(shell.verify("A-1 x\nA-2 y\nA-2 z\n").is_err());
        assert!(shell.verify("A-2 y\n").is_err());
        // The marker starts the deadline, and a greeter that never comes
        // is named.
        let mut waiting = SerialShell::new(&steps);
        waiting
            .poll_with(&mut send, &mut no_slot, true, false, b"")
            .unwrap();
        waiting.until = Some(Instant::now());
        let error = waiting
            .poll_with(&mut send, &mut no_slot, true, false, b"")
            .unwrap_err();
        assert!(error.contains("greeter"), "{error}");
        let mut silent = SerialShell::new(&steps);
        silent
            .poll_with(&mut send, &mut no_slot, true, true, b"")
            .unwrap();
        silent.until = Some(Instant::now());
        let error = silent
            .poll_with(&mut send, &mut no_slot, true, true, b"")
            .unwrap_err();
        assert!(error.contains("did not report A-1"), "{error}");
    }

    /// A step's slot action is sent once, before its line is typed; one
    /// the monitor refuses fails the step with nothing typed.
    #[test]
    fn a_steps_machine_change_comes_first_and_once() {
        let events = std::cell::RefCell::new(Vec::new());
        let mut send = |line: &str| {
            events.borrow_mut().push(String::from(line));
            Ok(())
        };
        let mut plugged = step("one", "A-1", "x");
        plugged.slot = Some(SlotAction::Attach);
        let steps = [plugged, step("two", "A-2", "y")];
        let mut slot = |action| {
            assert_eq!(action, SlotAction::Attach);
            events.borrow_mut().push(String::from("attach"));
            Ok(())
        };
        let mut shell = SerialShell::new(&steps);
        shell
            .poll_with(&mut send, &mut slot, true, false, b"")
            .unwrap();
        assert!(events.borrow().is_empty(), "not before the greeter");
        shell
            .poll_with(&mut send, &mut slot, true, true, b"")
            .unwrap();
        assert_eq!(*events.borrow(), ["attach", "one"]);
        shell
            .poll_with(&mut send, &mut slot, true, true, b"")
            .unwrap();
        shell
            .poll_with(&mut send, &mut slot, true, true, b"A-1 x\n")
            .unwrap();
        shell
            .poll_with(&mut send, &mut slot, true, true, b"A-1 x\n")
            .unwrap();
        assert_eq!(
            *events.borrow(),
            ["attach", "one", "two"],
            "once, and not for a plain step"
        );
        let mut refused = SerialShell::new(&steps);
        let mut refusing = |_| Err(String::from("no such bus"));
        let typed = std::cell::Cell::new(0);
        let mut counting = |_: &str| {
            typed.set(typed.get() + 1);
            Ok(())
        };
        let error = refused
            .poll_with(&mut counting, &mut refusing, true, true, b"")
            .unwrap_err();
        assert!(
            error.contains("A-1 step") && error.contains("no such bus"),
            "{error}"
        );
        assert_eq!(typed.get(), 0, "the refused step typed nothing");
    }
}
