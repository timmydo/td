//! One handoff through the desktop portal, with or without the web package.
use super::*;
use crate::portal_open::{self, Failure};
use std::process::{Command, Stdio};

pub(super) const REFUSED: &str = "Firefox handoff refused";
pub(super) const BUSY: &str = "already asking Firefox";
const LIMIT: Duration = Duration::from_secs(40);

pub(super) struct Target {
    link: td_alloc::BudgetString,
    posted: bool,
}

impl Target {
    pub(super) fn capture(
        budget: &Budget,
        url: &Url,
        fragment: Option<&str>,
        posted: bool,
    ) -> Result<Self, &'static str> {
        let mut buf = [0u8; crate::links::MAX_URL_BYTES];
        // td-url keeps the fragment verbatim. Preserve existing escapes.
        let suffix = fmt::from_fn(|out| {
            let Some(fragment) = fragment else {
                return Ok(());
            };
            out.write_str("#")?;
            for byte in fragment.bytes() {
                match byte {
                    0..=b' ' | b'"' | b'<' | b'>' | b'`' | 127..=255 => write!(out, "%{byte:02X}")?,
                    _ => write!(out, "{}", char::from(byte))?,
                }
            }
            Ok(())
        });
        let text = td_alloc::format_into(
            &mut buf,
            format_args!("{}{}{suffix}", url.origin(), url.path_and_query()),
        )
        .map_err(|_| "address too long for Firefox")?;
        if !crate::links::link(text) {
            return Err(REFUSED);
        }
        let link =
            td_alloc::BudgetString::copy(budget, text).map_err(|_| "no memory for the address")?;
        Ok(Self { link, posted })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Answer {
    Opened,
    Absent,
    Refused,
    Late,
}

impl Answer {
    fn message(self, posted: bool) -> &'static str {
        match (self, posted) {
            (Self::Opened, false) => "opened in Firefox",
            (Self::Opened, true) => "opened in Firefox without sending the form again",
            (Self::Absent, _) => "Firefox is not running",
            (Self::Refused, _) => REFUSED,
            (Self::Late, _) => "Firefox did not answer in time",
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) enum Client {
    #[default]
    Unavailable,
    Package,
    Host(&'static Desktop),
}

impl Client {
    fn launch(self, link: &str) -> Answer {
        match self {
            Self::Unavailable => Answer::Refused,
            Self::Host(desktop) => match desktop.firefox(link) {
                Ok(()) => Answer::Opened,
                Err(Failure::NoBrowser) => Answer::Absent,
                Err(Failure::TimedOut) => Answer::Late,
                Err(_) => Answer::Refused,
            },
            Self::Package => run_helper(
                Command::new("/app/bin/td-open")
                    .env(portal_open::WEB_HANDOFF, "1")
                    .args(["--with", "firefox", link]),
                LIMIT,
            ),
        }
    }
}

fn run_helper(command: &mut Command, limit: Duration) -> Answer {
    let Ok(mut child) = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Answer::Refused;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(0) => Answer::Opened,
                    Some(code) if code == i32::from(portal_open::ABSENT) => Answer::Absent,
                    Some(code) if code == i32::from(portal_open::LATE_REPLY) => Answer::Late,
                    _ => Answer::Refused,
                }
            }
            Ok(None) if start.elapsed() < limit => std::thread::sleep(Duration::from_millis(50)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return if result.is_err() {
                    Answer::Refused
                } else {
                    Answer::Late
                };
            }
        }
    }
}

#[cfg(test)]
type TestOpener = Arc<dyn Fn(&str) -> Answer + Send + Sync>;

#[derive(Default)]
pub(super) struct Handoff {
    pub(super) client: Client,
    pub(super) until: Option<Instant>,
    pub(super) confirmed: bool,
    pub(super) pending: Option<Receiver<Answer>>,
    posted: bool,
    #[cfg(test)]
    pub(super) test_open: Option<TestOpener>,
}

impl App {
    pub(super) fn send_firefox(&mut self, target: Target) {
        if self.driven || self.firefox.pending.is_some() {
            return;
        }
        let client = self.firefox.client;
        let bytes = if matches!(client, Client::Package) {
            8 << 20
        } else {
            1 << 20
        };
        let Ok(room) = self.renderer.budget().charge(bytes) else {
            self.message = Some(Cow::Borrowed("no memory to ask Firefox"));
            return;
        };
        let (send, answer) = mpsc::channel();
        let Target { link, posted } = target;
        #[cfg(test)]
        let test_open = self.firefox.test_open.as_ref().map(Arc::clone);
        if std::thread::Builder::new()
            .stack_size(512 << 10)
            .spawn(move || {
                let _room = room;
                #[cfg(test)]
                if let Some(open) = test_open {
                    let _ = send.send(open(link.as_str()));
                    return;
                }
                let reply = client.launch(link.as_str());
                let _ = send.send(reply);
            })
            .is_err()
        {
            self.message = Some(Cow::Borrowed(REFUSED));
            return;
        }
        self.firefox.pending = Some(answer);
        self.firefox.until = Instant::now().checked_add(LIMIT);
        self.firefox.posted = posted;
        self.firefox.confirmed |= self.private;
        self.message = Some(Cow::Borrowed(if posted {
            "asking Firefox to open the address without sending the form again"
        } else {
            "asking Firefox to open the address"
        }));
        self.redraw = true;
    }

    pub(super) fn settle_firefox(&mut self) {
        let Some(answer) = &self.firefox.pending else {
            return;
        };
        let result = match answer.try_recv() {
            Ok(answer) => answer,
            Err(TryRecvError::Empty) => {
                // A host socket with a full backlog can stall in connect.
                // Keep its one worker slot until it actually returns.
                if self
                    .firefox
                    .until
                    .is_some_and(|until| Instant::now() >= until)
                {
                    self.firefox.until = None;
                    self.message = Some(Cow::Borrowed(Answer::Late.message(false)));
                    self.redraw = true;
                }
                return;
            }
            Err(TryRecvError::Disconnected) => Answer::Refused,
        };
        self.firefox.pending = None;
        if self.firefox.until.take().is_none() {
            return;
        }
        self.message = Some(Cow::Borrowed(result.message(self.firefox.posted)));
        self.redraw = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const HELPER: &str = "TD_WEB_TEST_FIREFOX_CHILD";

    #[test]
    fn firefox_fixture() {
        if let Ok(value) = std::env::var(HELPER) {
            if value == "wait" {
                std::thread::sleep(Duration::from_secs(60));
            }
            std::process::exit(value.parse().unwrap_or(1));
        }
    }

    #[test]
    fn firefox_reaps_a_stalled_opener_and_maps_the_status() -> std::io::Result<()> {
        for (reply, expected) in [
            ("0", Answer::Opened),
            ("1", Answer::Refused),
            ("3", Answer::Absent),
            ("4", Answer::Late),
            ("wait", Answer::Late),
        ] {
            let mut command = Command::new(std::env::current_exe()?);
            command
                .args(["--exact", "app::firefox::tests::firefox_fixture"])
                .env(HELPER, reply);
            let deadline = if reply == "wait" {
                Duration::from_millis(100)
            } else {
                LIMIT
            };
            assert_eq!(run_helper(&mut command, deadline), expected);
        }
        Ok(())
    }
}
