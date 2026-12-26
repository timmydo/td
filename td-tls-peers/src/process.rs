//! One run of the `openssl` program, driven through its pipes.
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// When something is taken to hang. Nothing that goes well waits for it, so it
/// is long enough for a machine with much other work.
pub const PATIENCE: Duration = Duration::from_secs(300);
const PAUSE: Duration = Duration::from_millis(2);
/// `s_client` and `s_server` print these among the data they receive.
const NOISE: &[&str] = &["read R BLOCK\n", "write W BLOCK\n"];

/// What one of its pipes has carried, and the thread that empties it.
struct Pipe {
    said: Arc<Mutex<Vec<u8>>>,
    reader: JoinHandle<()>,
}

pub struct OpenSsl {
    child: Child,
    lines: Option<Sender<Vec<u8>>>,
    /// Apart, as nothing orders what one says against the other.
    stdout: Pipe,
    stderr: Pipe,
    /// How much of its stdout earlier waits have used up.
    seen: usize,
}

pub fn wait<T>(
    what: &str,
    mut ready: impl FnMut() -> Result<Option<T>, String>,
) -> Result<T, String> {
    let start = Instant::now();
    loop {
        if let Some(value) = ready()? {
            return Ok(value);
        }
        if start.elapsed() > PATIENCE {
            return Err(format!("gave up waiting for {what}"));
        }
        std::thread::sleep(PAUSE);
    }
}

impl Pipe {
    fn new(mut from: impl Read + Send + 'static) -> Self {
        let said = Arc::new(Mutex::new(vec![]));
        let into = said.clone();
        let reader = std::thread::spawn(move || {
            let mut part = [0; 4096];
            loop {
                match from.read(&mut part) {
                    Ok(0) => break,
                    Ok(length) => into
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend_from_slice(part.get(..length).unwrap_or_default()),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        Self { said, reader }
    }

    fn text(&self) -> String {
        let said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&said).into_owned()
    }
}

/// Where `text` ends in `printed`, which may have `NOISE` before and within it.
fn end_of(text: &str, printed: &str) -> Option<usize> {
    let mut quiet = printed.to_string();
    for noise in NOISE {
        quiet = quiet.replace(noise, "");
    }
    let mut left = quiet.find(text)? + text.len();
    let mut rest = printed;
    while left > 0 {
        rest = match NOISE.iter().find_map(|noise| rest.strip_prefix(noise)) {
            Some(after) => after,
            None => {
                let mut chars = rest.chars();
                left = left.saturating_sub(chars.next()?.len_utf8());
                chars.as_str()
            }
        };
    }
    Some(printed.len() - rest.len())
}

/// `openssl` with nothing of the caller's environment, in `dir`.
fn command<A: AsRef<OsStr>>(openssl: &Path, dir: &Path, args: &[A]) -> Command {
    let mut command = Command::new(openssl);
    command
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("OPENSSL_CONF", "openssl.cnf")
        .env("LC_ALL", "C");
    command
}

/// Run a command that ends by itself.
pub fn run(openssl: &Path, dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = command(openssl, dir, args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("openssl: {e}"))?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr);
        return Err(format!("openssl {}: {why}", args.join(" ")));
    }
    Ok(output.stdout)
}

impl OpenSsl {
    pub fn start<A: AsRef<OsStr>>(openssl: &Path, dir: &Path, args: &[A]) -> Result<Self, String> {
        let mut child = command(openssl, dir, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("openssl: {e}"))?;
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(mut stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
            return Err("openssl: no pipes".into());
        };
        let (lines, queue) = channel::<Vec<u8>>();
        // Its own thread, as OpenSSL reads no more while td does not.
        std::thread::spawn(move || {
            for line in queue {
                if stdin.write_all(&line).and_then(|()| stdin.flush()).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            lines: Some(lines),
            stdout: Pipe::new(stdout),
            stderr: Pipe::new(stderr),
            seen: 0,
        })
    }

    /// All it has printed, its errors last.
    pub fn output(&self) -> String {
        format!("{}\n{}", self.stdout.text(), self.stderr.text())
    }

    /// Type this: data for the peer, or a command of one letter and a newline.
    pub fn say(&self, text: &str) -> Result<(), String> {
        let lines = self.lines.as_ref().ok_or("its input is closed")?;
        lines
            .send(text.as_bytes().to_vec())
            .map_err(|_| "it takes no input".into())
    }

    /// Wait for what `ready` looks for in its output, or for its end.
    pub fn look<T>(
        &mut self,
        what: &str,
        ready: impl Fn(&str, &str) -> Option<T>,
    ) -> Result<T, String> {
        let found = wait(&format!("OpenSSL to print {what}"), || {
            // Asked first: what it printed before its end is then all there.
            let over = self.is_drained();
            match ready(&self.stdout.text(), &self.stderr.text()) {
                None if over => Err(format!("it ended without {what}")),
                found => Ok(found),
            }
        });
        found.map_err(|why| format!("{why}: {}", self.output()))
    }

    /// Wait until it has printed `text` after what earlier waits found.
    pub fn until(&mut self, text: &str) -> Result<(), String> {
        let what = format!("{:?}", text.get(..60).unwrap_or(text));
        let seen = self.seen;
        self.seen += self.look(&what, |stdout, _| {
            end_of(text, stdout.get(seen..).unwrap_or_default())
        })?;
        Ok(())
    }

    pub fn is_over(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    /// Whether it has ended and all it printed is here.
    fn is_drained(&mut self) -> bool {
        self.is_over() && self.stdout.reader.is_finished() && self.stderr.reader.is_finished()
    }

    /// Wait until it has ended, and give all it printed.
    pub fn finish(&mut self) -> Result<String, String> {
        wait("OpenSSL to end", || Ok(self.is_drained().then_some(())))?;
        Ok(self.output())
    }

    /// End it at once, so that its socket closes without a word.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for OpenSsl {
    fn drop(&mut self) {
        self.lines = None;
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_found_is_not_found_again() {
        let noise = NOISE.concat();
        for printed in [
            "ab\ncd\n".to_string(),
            format!("{noise}ab\ncd\n"),
            format!("{noise}{noise}{noise}é ab{noise}\ncd\n"),
        ] {
            let rest = end_of("ab\n", &printed).and_then(|end| printed.get(end..));
            assert_eq!(rest, Some("cd\n"));
        }
        assert_eq!(end_of("ab\n", &noise), None);
    }
}
