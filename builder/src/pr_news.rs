//! `td-builder pr-news`: ends when an agent's PRs have news, so that the tool
//! which runs it in the background goes on (`DEVELOPMENT.md`, "News of your
//! PRs"). Each question to the forge is short and holds nothing there.
use std::io::{self, Write};
use std::process::{Command, ExitCode, Output, Stdio};
use std::time::Duration;

const USAGE: &str = "usage: td-builder pr-news [--once] [since=MARK] BRANCH...";

/// Twenty agents then ask the forge one question of about 50 ms every three
/// seconds, and news is a minute late at most.
const PAUSE: Duration = Duration::from_secs(60);
/// How many questions in a row may go without an answer. An update of the
/// forge keeps it away for some minutes; ssh gives the same status for a
/// refused key or an unknown host, which never get better.
const UNANSWERED: u32 = 15;

/// The forge's statuses for `news` that found none, and for a database that
/// does not answer now; and ssh's own, for no connection.
const NO_NEWS: i32 = 3;
const LATER: i32 = 75;
const NO_CONNECTION: i32 = 255;

/// What one question gave, with what was written.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    News,
    Nothing,
    /// No answer now, and perhaps one later.
    Later,
    Refused,
}

fn answer(status: Option<i32>) -> Answer {
    match status {
        Some(0) => Answer::News,
        Some(NO_NEWS) => Answer::Nothing,
        Some(LATER | NO_CONNECTION) => Answer::Later,
        _ => Answer::Refused,
    }
}

/// The ssh host and the project of a remote's address, `HOST:PROJECT` or
/// `ssh://HOST/PROJECT`.
fn forge(url: &str) -> Option<(&str, &str)> {
    let (host, project) = match url.strip_prefix("ssh://") {
        Some(rest) => rest.split_once('/')?,
        None => url.split_once(':')?,
    };
    let plain = !host.is_empty() && !host.starts_with('-') && !host.contains(['/', ':']);
    (plain && !project.is_empty() && !project.starts_with('/')).then_some((host, project))
}

/// Ask until there is news or a refusal. Whether it was news, with the last
/// answer.
fn watch<T>(
    mut ask: impl FnMut() -> io::Result<(Answer, T)>,
    mut pause: impl FnMut(),
) -> io::Result<(Answer, T)> {
    let mut unanswered = 0;
    loop {
        let (answer, said) = ask()?;
        match answer {
            Answer::News | Answer::Refused => return Ok((answer, said)),
            Answer::Nothing => unanswered = 0,
            Answer::Later => {
                unanswered += 1;
                if unanswered >= UNANSWERED {
                    return Ok((answer, said));
                }
            }
        }
        pause();
    }
}

fn ask(host: &str, project: &str, words: &[String]) -> io::Result<(Answer, Output)> {
    let out = Command::new("ssh")
        // Neither a question nor a dead connection may hold it for ever.
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=30"])
        .args(["-o", "ServerAliveInterval=15"])
        .args([host, "news", project])
        .args(words)
        .stdin(Stdio::null())
        .output()?;
    Ok((answer(out.status.code()), out))
}

fn run(args: &[String]) -> io::Result<u8> {
    let (once, words) = match args.split_first() {
        Some((first, rest)) if first == "--once" => (true, rest),
        _ => (false, args),
    };
    let names = words.iter().filter(|w| !w.starts_with("since="));
    if names.count() == 0 || words.iter().any(|w| w.starts_with('-')) {
        writeln!(io::stderr(), "{USAGE}")?;
        return Ok(2);
    }
    let remote = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .stderr(Stdio::inherit())
        .output()?;
    let url = std::str::from_utf8(&remote.stdout).unwrap_or("").trim();
    let Some((host, project)) = forge(url) else {
        writeln!(
            io::stderr(),
            "td-builder pr-news: `origin' names no forge over ssh: {url:?}"
        )?;
        return Ok(1);
    };
    let question = || ask(host, project, words);
    let (answer, said) = match once {
        true => question()?,
        false => watch(question, || std::thread::sleep(PAUSE))?,
    };
    io::stderr().write_all(&said.stderr)?;
    io::stdout().write_all(&said.stdout)?;
    match answer {
        Answer::News => return Ok(0),
        Answer::Nothing => writeln!(io::stdout(), "nothing new")?,
        Answer::Later if once => writeln!(io::stderr(), "td-builder pr-news: no answer now")?,
        Answer::Later => writeln!(
            io::stderr(),
            "td-builder pr-news: gave up: {host} did not answer {UNANSWERED} times in a row, \
             which is longer than an update takes. This was no news of your PRs."
        )?,
        Answer::Refused => writeln!(
            io::stderr(),
            "td-builder pr-news: {host} refused the question. This was no news of your PRs."
        )?,
    }
    Ok(match answer {
        Answer::Nothing => NO_NEWS as u8,
        _ => 1,
    })
}

pub fn cli(args: &[String]) -> ExitCode {
    match run(args) {
        Ok(status) => ExitCode::from(status),
        Err(e) => {
            let _ = writeln!(io::stderr(), "td-builder pr-news: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The answers in order, each a status, and how often it paused.
    fn watched(statuses: &[i32]) -> (Answer, i32, usize) {
        let (mut left, mut pauses) = (statuses.iter(), 0);
        let ask = || {
            let status = *left.next().unwrap();
            Ok((answer(Some(status)), status))
        };
        let (answer, last) = watch(ask, || pauses += 1).unwrap();
        (answer, last, pauses)
    }

    #[test]
    fn it_waits_for_news_through_an_update_of_the_forge() {
        assert_eq!(watched(&[0]), (Answer::News, 0, 0));
        assert_eq!(
            watched(&[3, 255, 255, 75, 3, 0]),
            (Answer::News, 0, 5),
            "a restart ends no watch"
        );
        assert_eq!(watched(&[3, 1]), (Answer::Refused, 1, 1));
        // Killed by a signal.
        assert_eq!(answer(None), Answer::Refused);
    }

    #[test]
    fn a_forge_that_never_answers_ends_it() {
        let most = UNANSWERED as usize;
        for status in [LATER, NO_CONNECTION] {
            let gone = vec![status; most];
            assert_eq!(watched(&gone), (Answer::Later, status, most - 1));
        }
        // Only a row of them counts: one answer between starts it again.
        let mut mixed = vec![NO_CONNECTION; most - 1];
        mixed.push(NO_NEWS);
        mixed.extend(vec![LATER; most - 1]);
        mixed.push(0);
        assert_eq!(watched(&mixed).0, Answer::News);
    }

    #[test]
    fn the_forge_is_where_origin_points() {
        assert_eq!(forge("td-forge:td.git"), Some(("td-forge", "td.git")));
        assert_eq!(forge("ssh://a@h/td.git"), Some(("a@h", "td.git")));
        for other in [
            "",
            "/srv/td.git",
            "../td:x",
            "https://example.org/td.git",
            "ssh://h:22/td.git",
            "-oProxyCommand=x:td.git",
            "h:/srv/td.git",
            "h:",
        ] {
            assert_eq!(forge(other), None, "{other}");
        }
    }
}
