//! Give an agent sandbox its own forge key. The sandbox account holds the
//! key, alias and pin; only the public half leaves it. Every step is a
//! program run inside the sandbox with exact arguments, never a shell.
use crate::admin;
use crate::profile::Result;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::Duration;
use td_alloc::format_into;
use td_primitives::sha::{Digest, Sha256};

const INVALID: &str = "invalid enroll request, see --help";
const DEADLINE: Duration = Duration::from_secs(60);
const MAX_CONFIG: usize = 16384;
/// What the sandbox calls the forge, in its ssh files.
const ALIAS: &str = "td-forge";
const MAX_HOME: usize = 256;
// A full list-keys reply, and the byte that shows its end: 512 rows of
// fingerprint, the longest role, label, actor and time.
const MAX_LIST: usize = 512 * (50 + 208 + 64 + 64 + 20 + 5) + 1;
const WIRE: &[u8] = b"\0\0\0\x0bssh-ed25519\0\0\0\x20";

/// One program run, inside the sandbox or as the forge operator.
pub(crate) enum Call<'a> {
    Sandbox(&'a [&'a str], Option<&'a [u8]>),
    Operator(&'a [&'a str]),
}

/// Runs a call, filling `buf` with its output. `None` when it failed.
pub(crate) type Runner<'r> = dyn FnMut(&Call<'_>, &mut [u8]) -> Option<usize> + 'r;

/// `enroll forge [--apply] SANDBOX AGENT OPERATOR_ALIAS|--pin FILE` with
/// the context's review host.
pub(crate) fn run(host: &str, args: &[&str], out: &mut impl Write) -> Result<()> {
    let apply = args.strip_prefix(&["--apply"]);
    let request = match apply.unwrap_or(args) {
        [sandbox, agent, "--pin", file] => Request::new(host, sandbox, agent, Pin::File(file)),
        [sandbox, agent, operator] if admin::valid_host(operator) => {
            Request::new(host, sandbox, agent, Pin::Operator(operator))
        }
        _ => None,
    }
    .ok_or(INVALID)?;
    if apply.is_none() {
        return request.plan(out);
    }
    let mut pin = [0; 512];
    let pin = match request.pin {
        Pin::File(file) => read_pin(file, host, &mut pin)?,
        Pin::Operator(_) => "",
    };
    let sandbox = request.sandbox;
    let operator = match request.pin {
        Pin::Operator(alias) => Some(alias),
        Pin::File(_) => None,
    };
    request.enroll(pin, out, &mut |call, buf| {
        real(sandbox, operator, call, buf)
    })
}

enum Pin<'a> {
    Operator(&'a str),
    File(&'a str),
}

struct Request<'a> {
    host: &'a str,
    sandbox: &'a str,
    agent: &'a str,
    pin: Pin<'a>,
}

impl<'a> Request<'a> {
    fn new(host: &'a str, sandbox: &'a str, agent: &'a str, pin: Pin<'a>) -> Option<Self> {
        let word = |s: &str, extra: &[u8]| {
            (1..=64).contains(&s.len())
                && s.starts_with(|c: char| c.is_ascii_alphanumeric())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
        };
        // td-sandbox's names: lowercase, beginning with a letter.
        let sandboxed = word(sandbox, b"._-")
            && sandbox.starts_with(|c: char| c.is_ascii_lowercase())
            && !sandbox.bytes().any(|b| b.is_ascii_uppercase());
        // The agent is a forge name; the sandbox doubles as the key's label.
        (sandboxed && word(agent, b"._-") && admin::valid_host(host)).then_some(Self {
            host,
            sandbox,
            agent,
            pin,
        })
    }

    fn plan(&self, out: &mut impl Write) -> Result<()> {
        let (kind, source) = match self.pin {
            Pin::Operator(alias) => ("operator", alias),
            Pin::File(file) => ("file", file),
        };
        let mut quoted = [0; 1024];
        let source = json_string(source, &mut quoted)?;
        writeln!(
            out,
            r#"{{"mode":"plan","command":"enroll","host":"{}","sandbox":"{}","agent":"{}","pin":"{kind}","source":{source}}}"#,
            self.host, self.sandbox, self.agent
        )
        .map_err(|_| "output failed")
    }

    fn enroll(&self, pin: &str, out: &mut impl Write, run: &mut Runner<'_>) -> Result<()> {
        // Room for the path, its newline and the byte that shows the end.
        let mut home = [0; MAX_HOME + 2];
        let n = run(&Call::Sandbox(&["printenv", "HOME"], None), &mut home)
            .ok_or("cannot read the sandbox's HOME")?;
        let home = home
            .get(..n)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| h.strip_suffix('\n'))
            .filter(|h| safe_path(h))
            .ok_or("the sandbox's HOME is not a plain absolute path")?;
        let mut paths = [[0; MAX_HOME + 64]; 5];
        let [dir, key, public, known, config] = &mut paths;
        let dir = format_into(dir, format_args!("{home}/.ssh")).map_err(|_| INVALID)?;
        let key = format_into(key, format_args!("{dir}/{ALIAS}")).map_err(|_| INVALID)?;
        let public = format_into(public, format_args!("{key}.pub")).map_err(|_| INVALID)?;
        let known = format_into(known, format_args!("{key}-known_hosts")).map_err(|_| INVALID)?;
        let config = format_into(config, format_args!("{dir}/config")).map_err(|_| INVALID)?;
        sandbox(run, &["mkdir", "-p", dir], "cannot create ~/.ssh")?;
        sandbox(run, &["chmod", "700", dir], "cannot make ~/.ssh private")?;

        // The key: kept when present, else made with an empty comment.
        let mut text = [0; 1024];
        let n = match run(&Call::Sandbox(&["cat", public], None), &mut text) {
            Some(n) => n,
            None => {
                let words = &[
                    "ssh-keygen",
                    "-q",
                    "-t",
                    "ed25519",
                    "-N",
                    "",
                    "-C",
                    "",
                    "-f",
                    key,
                ];
                sandbox(run, words, "cannot make the sandbox's forge key")?;
                writeln!(out, "made {key}").map_err(|_| "output failed")?;
                run(&Call::Sandbox(&["cat", public], None), &mut text)
                    .ok_or("cannot read the new forge key")?
            }
        };
        let blob = text
            .get(..n)
            .and_then(public_blob)
            .ok_or("the sandbox's td-forge.pub is not one Ed25519 key")?;

        // A key held by another role stops here, before anything changes.
        let fingerprint = Fingerprint(decode(blob).ok_or(INVALID)?);
        let delegate = match self.pin {
            Pin::File(_) => false,
            Pin::Operator(_) => {
                let mut list = [0; MAX_LIST];
                let n = run(&Call::Operator(&["list-keys"]), &mut list)
                    .ok_or("cannot list the forge's delegated keys")?;
                let listed = list
                    .get(..n)
                    .and_then(|l| std::str::from_utf8(l).ok())
                    .ok_or("the forge's key list is not text")?;
                match delegated(listed, &fingerprint) {
                    Some(role) if role == ["agent", self.agent] => false,
                    Some(_) => return Err("the sandbox's key is delegated to another role"),
                    None => true,
                }
            }
        };

        // The pin, the forge's own key under the name td-ssh looks up.
        let mut reply = [0; 512];
        let host_key = match pin {
            "" => {
                let n = run(&Call::Operator(&["host-key"]), &mut reply)
                    .ok_or("cannot read the forge's host key")?;
                reply
                    .get(..n)
                    .and_then(|r| std::str::from_utf8(r).ok())
                    .and_then(|r| r.strip_prefix("ssh-ed25519 "))
                    .and_then(|r| r.strip_suffix('\n'))
                    .filter(|b| decode(b).is_some())
                    .ok_or("the forge's host key is not one Ed25519 key")?
            }
            line => line,
        };
        let mut line = [0; 512];
        let line = format_into(
            &mut line,
            format_args!("{} ssh-ed25519 {host_key}\n", self.host),
        )
        .map_err(|_| INVALID)?;
        let mut old = [0; 4096];
        let same = run(&Call::Sandbox(&["cat", known], None), &mut old)
            .and_then(|n| old.get(..n))
            .is_some_and(|o| o == line.as_bytes());
        if !same {
            replace(run, known, line.as_bytes())?;
            writeln!(out, "pinned {} in {known}", self.host).map_err(|_| "output failed")?;
        }

        // The alias, first so no earlier block's values win.
        let mut block = [0; 2048];
        let block = format_into(
            &mut block,
            format_args!(
                "Host td-forge\n    HostName {}\n    User td-git\n    IdentityFile {key}\n    \
                 IdentitiesOnly yes\n    HostKeyAlgorithms ssh-ed25519\n    \
                 UserKnownHostsFile {known}\n    GlobalKnownHostsFile /dev/null\n    \
                 StrictHostKeyChecking yes\n    BatchMode yes\n",
                self.host
            ),
        )
        .map_err(|_| INVALID)?;
        let mut current = [0; MAX_CONFIG + 1];
        let n = match run(&Call::Sandbox(&["cat", config], None), &mut current) {
            Some(n) => n,
            // Only a missing file reads as empty, never one too large to read.
            None if run(
                &Call::Sandbox(&["stat", "-c", "%s", config], None),
                &mut reply,
            )
            .is_none() =>
            {
                0
            }
            None => return Err("cannot read the sandbox's ~/.ssh/config"),
        };
        let current = current
            .get(..n)
            .filter(|c| c.len() <= MAX_CONFIG)
            .and_then(|c| std::str::from_utf8(c).ok())
            .ok_or("the sandbox's ~/.ssh/config is too large or not UTF-8")?;
        let mut next = [0; MAX_CONFIG + 2048];
        let next = with_alias(current, block, &mut next)?;
        if next != current {
            replace(run, config, next.as_bytes())?;
            writeln!(out, "wrote the td-forge alias to {config}").map_err(|_| "output failed")?;
        }

        // The delegation, unless this key already holds it.
        let Pin::Operator(_) = self.pin else {
            return writeln!(
                out,
                "ask the operator to run: ssh operator add-key agent {} {blob} {}\n\
                 then check: td-sandbox run {} -- git ls-remote td-forge:td.git refs/heads/main",
                self.agent, self.sandbox, self.sandbox
            )
            .map_err(|_| "output failed");
        };
        if delegate {
            let words = &["add-key", "agent", self.agent, blob, self.sandbox];
            run(&Call::Operator(words), &mut reply).ok_or("the forge refused the key")?;
            writeln!(out, "delegated {fingerprint} to agent {}", self.agent)
                .map_err(|_| "output failed")?;
        }

        let words = &["git", "ls-remote", "td-forge:td.git", "refs/heads/main"];
        let n = run(&Call::Sandbox(words, None), &mut reply)
            .ok_or("the sandbox cannot read td.git through td-forge")?;
        let head = reply
            .get(..n)
            .and_then(|r| std::str::from_utf8(r).ok())
            .and_then(|r| r.strip_suffix("\trefs/heads/main\n"))
            .filter(|h| matches!(h.len(), 40 | 64) && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or("the sandbox read no main from td.git")?;
        writeln!(
            out,
            "{} reads main {head} as agent {}",
            self.sandbox, self.agent
        )
        .map_err(|_| "output failed")
    }
}

fn sandbox(run: &mut Runner<'_>, words: &[&str], error: &'static str) -> Result<()> {
    let mut sink = [0; 256];
    run(&Call::Sandbox(words, None), &mut sink)
        .map(drop)
        .ok_or(error)
}

// Write a whole file through a sibling, so a reader sees old or new.
fn replace(run: &mut Runner<'_>, file: &str, bytes: &[u8]) -> Result<()> {
    let mut tmp = [0; MAX_HOME + 80];
    let tmp = format_into(&mut tmp, format_args!("{file}.td-infra")).map_err(|_| INVALID)?;
    // tee echoes its input; the extra byte shows the end.
    let mut echo = [0; MAX_CONFIG + 2048 + 1];
    run(&Call::Sandbox(&["tee", tmp], Some(bytes)), &mut echo)
        .ok_or("cannot write in the sandbox")?;
    sandbox(run, &["chmod", "600", tmp], "cannot write in the sandbox")?;
    sandbox(run, &["mv", "-f", tmp, file], "cannot write in the sandbox")
}

// The config with one `Host td-forge` block, the given one, ahead of every
// other block so none of their values wins. The old block goes with the
// blank lines after it. Lines before the first `Host` or `Match` apply to
// every host; under the new first block they would apply to td-forge
// alone, so they move under `Host *`, which applies them to every host as
// before and still after td-forge's own values. Everything else stays.
fn with_alias<'b>(current: &str, block: &str, buf: &'b mut [u8]) -> Result<&'b str> {
    let mut span = None;
    let mut open = None;
    let mut offset = 0;
    for line in current.split_inclusive('\n') {
        if let Some((keyword, args)) = directive(line) {
            let host = keyword.eq_ignore_ascii_case("host");
            if host || keyword.eq_ignore_ascii_case("match") {
                if let Some(start) = open.take() {
                    span = close(span, start, offset)?;
                }
                if host && only_pattern(args, ALIAS) {
                    open = Some(offset);
                }
            }
        }
        offset += line.len();
    }
    if let Some(start) = open {
        span = close(span, start, offset)?;
    }
    let (before, after) = match span {
        Some((a, b)) => (current.get(..a), current.get(b..)),
        None => (Some(""), Some(current)),
    };
    let (before, after) = (before.ok_or(INVALID)?, after.ok_or(INVALID)?);
    let mut joined = [0; MAX_CONFIG + 1];
    let rest = format_into(&mut joined, format_args!("{before}{after}"))
        .map_err(|_| "the sandbox's ~/.ssh/config is too large")?;
    let rest = skip_blank(rest);
    let global = rest
        .lines()
        .take_while(|line| {
            !directive(line).is_some_and(|(keyword, _)| {
                keyword.eq_ignore_ascii_case("host") || keyword.eq_ignore_ascii_case("match")
            })
        })
        .any(|line| !line.trim().is_empty());
    let gap = match (rest.is_empty(), global) {
        (true, _) => "",
        (false, false) => "\n",
        (false, true) => "\nHost *\n",
    };
    format_into(buf, format_args!("{block}{gap}{rest}"))
        .map_err(|_| "the sandbox's ~/.ssh/config is too large")
}

// A config line's keyword and arguments: `Keyword value`, `Keyword=value`
// or `Keyword = value`. `None` for a blank line or a comment.
fn directive(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let end = line
        .find(|c: char| c.is_ascii_whitespace() || c == '=')
        .unwrap_or(line.len());
    let (keyword, rest) = line.split_at_checked(end)?;
    let rest = rest.trim_start();
    Some((keyword, rest.strip_prefix('=').unwrap_or(rest).trim_start()))
}

// Whether `args` hold exactly one pattern, `name` in any case, quoted or
// not, before any trailing comment.
fn only_pattern(args: &str, name: &str) -> bool {
    let mut words = Words(args);
    matches!((words.next(), words.next()), (Some(w), None) if w.eq_ignore_ascii_case(name))
}

struct Words<'a>(&'a str);

impl<'a> Iterator for Words<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let s = self.0.trim_start();
        self.0 = "";
        if s.is_empty() || s.starts_with('#') {
            return None;
        }
        let (word, rest) = match s.strip_prefix('"') {
            // An unterminated quote names nothing.
            Some(quoted) => {
                let (word, rest) = quoted.split_at_checked(quoted.find('"')?)?;
                (word, rest.get(1..)?)
            }
            None => {
                s.split_at_checked(s.find(|c: char| c.is_ascii_whitespace()).unwrap_or(s.len()))?
            }
        };
        self.0 = rest;
        Some(word)
    }
}

fn close(span: Option<(usize, usize)>, start: usize, end: usize) -> Result<Option<(usize, usize)>> {
    match span {
        None => Ok(Some((start, end))),
        Some(_) => Err("the sandbox's ~/.ssh/config has more than one td-forge alias"),
    }
}

// `text` from its first line that is not blank.
fn skip_blank(mut text: &str) -> &str {
    while let Some((line, rest)) = text.split_once('\n') {
        if !line.trim().is_empty() {
            break;
        }
        text = rest;
    }
    if text.trim().is_empty() {
        ""
    } else {
        text
    }
}

// The key of `ssh-ed25519 BLOB [COMMENT]\n`.
fn public_blob(text: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(text).ok()?.strip_suffix('\n')?;
    if text.contains('\n') {
        return None;
    }
    let mut words = text.split(' ');
    let (Some("ssh-ed25519"), Some(blob)) = (words.next(), words.next()) else {
        return None;
    };
    decode(blob).map(|_| blob)
}

// The point of a canonical base64 Ed25519 wire blob.
pub(crate) fn decode(blob: &str) -> Option<[u8; 32]> {
    let mut wire = [0; 52];
    let n = td_encoding::from_base64_into(blob.as_bytes(), &mut wire)?;
    let wire = wire.get(..n)?;
    let mut canonical = [0; 68];
    let len = td_encoding::base64_into(wire, &mut canonical)?;
    if canonical.get(..len)? != blob.as_bytes() {
        return None;
    }
    wire.strip_prefix(WIRE)?.try_into().ok()
}

// The fingerprint list-keys prints for a key.
struct Fingerprint([u8; 32]);

impl core::fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut wire = [0; 51];
        let (head, tail) = wire.split_at_mut(WIRE.len());
        head.copy_from_slice(WIRE);
        tail.copy_from_slice(&self.0);
        let digest = Sha256::digest(&wire);
        let mut text = [0; 44];
        let len = td_encoding::base64_into(&digest, &mut text).ok_or(core::fmt::Error)?;
        let text = text.get(..len).and_then(|t| core::str::from_utf8(t).ok());
        let text = text.ok_or(core::fmt::Error)?;
        write!(f, "SHA256:{}", text.trim_end_matches('='))
    }
}

// The role list-keys shows for a fingerprint: the words between it and
// the label, actor and time.
fn delegated<'l>(list: &'l str, key: &Fingerprint) -> Option<RoleWords<'l>> {
    let mut want = [0; 64];
    let want = format_into(&mut want, format_args!("{key}")).ok()?;
    list.lines().find_map(|line| {
        let rest = line.strip_prefix(want)?.strip_prefix(' ')?;
        let mut words = rest.rsplitn(4, ' ');
        let (_, _, _, role) = (words.next()?, words.next()?, words.next()?, words.next()?);
        Some(RoleWords(role))
    })
}

struct RoleWords<'l>(&'l str);

impl PartialEq<[&str; 2]> for RoleWords<'_> {
    fn eq(&self, other: &[&str; 2]) -> bool {
        let mut words = self.0.split(' ');
        other.iter().all(|w| words.next() == Some(*w)) && words.next().is_none()
    }
}

fn safe_path(path: &str) -> bool {
    path.len() <= MAX_HOME
        && path.starts_with('/')
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
        && !path.split('/').any(|part| part == "..")
}

fn json_string<'b>(text: &str, buf: &'b mut [u8]) -> Result<&'b str> {
    if text
        .bytes()
        .any(|b| b == b'"' || b == b'\\' || b.is_ascii_control())
    {
        return Err(INVALID);
    }
    format_into(buf, format_args!("\"{text}\"")).map_err(|_| INVALID)
}

// The console-verified pin: one `HOST ssh-ed25519 KEY` line naming the
// context's review host. Returns the key.
fn read_pin<'b>(file: &str, host: &str, buf: &'b mut [u8; 512]) -> Result<&'b str> {
    let mut f = std::fs::File::open(file).map_err(|_| "cannot read the pin file")?;
    let mut n = 0;
    loop {
        let space = buf
            .get_mut(n..)
            .filter(|s| !s.is_empty())
            .ok_or("the pin file is too large")?;
        match f.read(space) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err("cannot read the pin file"),
        }
    }
    let text = buf
        .get(..n)
        .and_then(|t| std::str::from_utf8(t).ok())
        .ok_or(INVALID)?;
    let mut words = text.trim_end_matches('\n').split(' ');
    match (words.next(), words.next(), words.next(), words.next()) {
        (Some(name), Some("ssh-ed25519"), Some(key), None)
            if name == host && decode(key).is_some() =>
        {
            Ok(key)
        }
        _ => Err("the pin file must hold one REVIEW_HOST ssh-ed25519 KEY line"),
    }
}

fn real(sandbox: &str, operator: Option<&str>, call: &Call<'_>, buf: &mut [u8]) -> Option<usize> {
    match call {
        Call::Sandbox(words, input) => {
            let mut cmd = Command::new("td-sandbox");
            cmd.args(["run", sandbox, "--"]).args(*words);
            let input = match input {
                Some(bytes) => {
                    let (mut writer, reader) = UnixStream::pair().ok()?;
                    writer.write_all(bytes).ok()?;
                    drop(writer);
                    Stdio::from(OwnedFd::from(reader))
                }
                None => Stdio::null(),
            };
            let (status, n) = admin::exchange_with_input(cmd, input, DEADLINE, buf).ok()?;
            status.success().then_some(n)
        }
        Call::Operator(words) => {
            admin::exchange(admin::ssh(operator?, Some("td-git"), words), DEADLINE, buf).ok()
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use std::collections::BTreeMap;

    const HOST_KEY: [u8; 32] = [7; 32];

    fn blob(point: [u8; 32]) -> String {
        let mut wire = WIRE.to_vec();
        wire.extend_from_slice(&point);
        td_encoding::base64(&wire)
    }

    // A sandbox account's files and the forge's key table.
    #[derive(Default)]
    struct World {
        files: BTreeMap<String, String>,
        keys: Vec<String>,
        log: Vec<String>,
        operator: bool,
        // A file cat cannot read that stat still finds.
        unreadable: Option<&'static str>,
    }

    impl World {
        fn call(&mut self, call: &Call<'_>, buf: &mut [u8]) -> Option<usize> {
            let reply = match call {
                Call::Sandbox(words, input) => {
                    self.log.push(words.join(" "));
                    match *words {
                        ["printenv", "HOME"] => "/var/lib/td/workloads/98304\n".to_owned(),
                        ["mkdir", "-p", _] | ["chmod", _, _] => String::new(),
                        ["cat", file] if self.unreadable == Some(*file) => return None,
                        ["cat", file] => self.files.get(*file)?.clone(),
                        ["stat", "-c", "%s", file] if self.unreadable == Some(*file) => {
                            "99999\n".to_owned()
                        }
                        ["stat", "-c", "%s", file] => format!("{}\n", self.files.get(*file)?.len()),
                        ["ssh-keygen", .., "-f", key] => {
                            let public = format!("{key}.pub");
                            assert!(!self.files.contains_key(&public));
                            self.files
                                .insert(public, format!("ssh-ed25519 {}\n", blob([1; 32])));
                            String::new()
                        }
                        ["tee", file] => {
                            let text = String::from_utf8(input.unwrap().to_vec()).unwrap();
                            self.files.insert((*file).to_owned(), text.clone());
                            text
                        }
                        ["mv", "-f", from, to] => {
                            let text = self.files.remove(*from)?;
                            self.files.insert((*to).to_owned(), text);
                            String::new()
                        }
                        ["git", "ls-remote", "td-forge:td.git", "refs/heads/main"] => {
                            let pinned = self
                                .files
                                .get("/var/lib/td/workloads/98304/.ssh/td-forge-known_hosts")?;
                            assert_eq!(
                                pinned,
                                &format!("code.example.org ssh-ed25519 {}\n", blob(HOST_KEY))
                            );
                            self.keys
                                .iter()
                                .any(|k| k.contains(" agent alpha "))
                                .then(|| format!("{}\trefs/heads/main\n", "a".repeat(40)))?
                        }
                        other => panic!("unexpected sandbox call {other:?}"),
                    }
                }
                Call::Operator(words) => {
                    assert!(self.operator);
                    self.log.push(format!("operator {}", words.join(" ")));
                    match *words {
                        ["host-key"] => format!("ssh-ed25519 {}\n", blob(HOST_KEY)),
                        ["list-keys"] => self.keys.concat(),
                        ["add-key", "agent", agent, key, label] => {
                            let fp = Fingerprint(decode(key).unwrap());
                            self.keys.push(format!(
                                "{fp} agent {agent} {label} operator 2026-12-20T00:00:00Z\n"
                            ));
                            String::new()
                        }
                        other => panic!("unexpected operator call {other:?}"),
                    }
                }
            };
            buf[..reply.len()].copy_from_slice(reply.as_bytes());
            Some(reply.len())
        }

        fn writes(&self) -> Vec<&str> {
            self.log
                .iter()
                .map(String::as_str)
                .filter(|l| {
                    ["tee", "mv", "ssh-keygen", "operator add-key"]
                        .iter()
                        .any(|w| l.starts_with(w))
                })
                .collect()
        }
    }

    fn enroll(world: &mut World, pin: Pin<'_>, key: &str) -> Result<String> {
        let request = Request::new("code.example.org", "default", "alpha", pin).unwrap();
        let mut out = Vec::new();
        request.enroll(key, &mut out, &mut |call, buf| world.call(call, buf))?;
        Ok(String::from_utf8(out).unwrap())
    }

    const CONFIG: &str = "/var/lib/td/workloads/98304/.ssh/config";

    #[test]
    fn enrollment_is_idempotent() {
        let mut world = World {
            operator: true,
            ..World::default()
        };
        world.files.insert(
            CONFIG.to_owned(),
            "Host *\n    ServerAliveInterval 30\n\nHost td-forge\n    HostName old.example.org\n\nHost other\n    User me\n".to_owned(),
        );
        let first = enroll(&mut world, Pin::Operator("operator"), "").unwrap();
        assert!(
            first.contains("made /var/lib/td/workloads/98304/.ssh/td-forge\n"),
            "{first}"
        );
        assert!(first.contains("delegated SHA256:"), "{first}");
        assert!(first.ends_with(&format!(
            "default reads main {} as agent alpha\n",
            "a".repeat(40)
        )));
        assert_eq!(world.writes().len(), 6, "{:?}", world.writes());
        let config = &world.files[CONFIG];
        assert!(config.starts_with("Host td-forge\n    HostName code.example.org\n    User td-git\n    IdentityFile /var/lib/td/workloads/98304/.ssh/td-forge\n"), "{config}");
        assert!(config.contains("    UserKnownHostsFile /var/lib/td/workloads/98304/.ssh/td-forge-known_hosts\n    GlobalKnownHostsFile /dev/null\n    StrictHostKeyChecking yes\n    BatchMode yes\n\nHost *\n    ServerAliveInterval 30\n\nHost other\n    User me\n"), "{config}");
        assert!(!config.contains("old.example.org"));
        assert_eq!(world.keys.len(), 1);
        assert!(world.keys[0].contains(" agent alpha default operator "));
        // Again: nothing is written, made or delegated.
        world.log.clear();
        let second = enroll(&mut world, Pin::Operator("operator"), "").unwrap();
        assert!(world.writes().is_empty(), "{:?}", world.writes());
        assert_eq!(
            second,
            format!("default reads main {} as agent alpha\n", "a".repeat(40))
        );
        assert_eq!(world.keys.len(), 1);
    }

    #[test]
    fn a_key_held_by_another_role_is_refused() {
        let mut world = World {
            operator: true,
            ..World::default()
        };
        let key = "/var/lib/td/workloads/98304/.ssh/td-forge.pub".to_owned();
        world
            .files
            .insert(key, format!("ssh-ed25519 {} me@host\n", blob([3; 32])));
        let fp = Fingerprint([3; 32]);
        world
            .keys
            .push(format!("{fp} agent beta - operator 2026-12-20T00:00:00Z\n"));
        assert_eq!(
            enroll(&mut world, Pin::Operator("operator"), ""),
            Err("the sandbox's key is delegated to another role")
        );
        // Refused before any file in the sandbox changes.
        assert!(!world
            .log
            .iter()
            .any(|l| l.contains("ssh-keygen") || l.starts_with("tee")));
    }

    #[test]
    fn without_operator_access_it_prints_the_delegation() {
        let mut world = World::default();
        let pin = blob(HOST_KEY);
        let out = enroll(&mut world, Pin::File("pin"), &pin).unwrap();
        let key = blob([1; 32]);
        assert!(
            out.ends_with(&format!(
                "ask the operator to run: ssh operator add-key agent alpha {key} default\n\
             then check: td-sandbox run default -- git ls-remote td-forge:td.git refs/heads/main\n"
            )),
            "{out}"
        );
        assert!(world.files[CONFIG].starts_with("Host td-forge\n"));
    }

    #[test]
    fn plan_and_arguments() {
        let mut out = Vec::new();
        run(
            "code.example.org",
            &["default", "alpha", "operator"],
            &mut out,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "{\"mode\":\"plan\",\"command\":\"enroll\",\"host\":\"code.example.org\",\"sandbox\":\"default\",\"agent\":\"alpha\",\"pin\":\"operator\",\"source\":\"operator\"}\n"
        );
        for args in [
            &["default", "alpha"][..],
            &["default", "-alpha", "operator"],
            &["de fault", "alpha", "operator"],
            &["Default", "alpha", "operator"],
            &["1default", "alpha", "operator"],
            &["default", "alpha", "-oProxyCommand=x"],
            &["default", "alpha", "--pin"],
            &["--apply"],
        ] {
            assert_eq!(
                run("code.example.org", args, &mut Vec::new()),
                Err(INVALID),
                "{args:?}"
            );
        }
    }

    #[test]
    fn a_pin_file_names_the_review_host() {
        let dir = td_fs::TempDir::new("enroll-pin").unwrap();
        let file = dir.join("pin");
        let file = file.to_str().unwrap();
        let key = blob(HOST_KEY);
        let mut buf = [0; 512];
        std::fs::write(file, format!("code.example.org ssh-ed25519 {key}\n")).unwrap();
        assert_eq!(
            read_pin(file, "code.example.org", &mut buf),
            Ok(key.as_str())
        );
        for bad in [
            format!("other.example.org ssh-ed25519 {key}\n"),
            format!("code.example.org ssh-rsa {key}\n"),
            format!("code.example.org ssh-ed25519 {key} extra\n"),
            "code.example.org ssh-ed25519 AAAA\n".to_owned(),
        ] {
            std::fs::write(file, bad).unwrap();
            assert!(read_pin(file, "code.example.org", &mut [0; 512]).is_err());
        }
    }

    #[test]
    fn fingerprints_match_ssh_keygen() {
        assert_eq!(
            Fingerprint([1; 32]).to_string(),
            "SHA256:RXm/ruZ0eTzRXKwi1AQEDynB0VgHQ2ac9KPSFdf/YnA"
        );
        assert!(decode(&blob([1; 32])).is_some());
        assert!(decode("AAAA").is_none());
    }

    #[test]
    fn the_alias_replaces_only_its_own_block() {
        let block = "Host td-forge\n    User td-git\n";
        let mut buf = [0; 4096];
        assert_eq!(with_alias("", block, &mut buf).unwrap(), block);
        let mut buf = [0; 4096];
        assert_eq!(
            with_alias("Host a\n  User b\n", block, &mut buf).unwrap(),
            "Host td-forge\n    User td-git\n\nHost a\n  User b\n"
        );
        let mut buf = [0; 4096];
        let twice = "Host td-forge\n  User x\nHost td-forge\n  User y\n";
        assert!(with_alias(twice, block, &mut buf).is_err());
        // A block for td-forge among other patterns is not ours.
        let mut buf = [0; 4096];
        let shared = "Host td-forge other\n  User x\n";
        assert_eq!(
            with_alias(shared, block, &mut buf).unwrap(),
            format!("{block}\n{shared}")
        );
    }

    // The alias applied twice gives the same file.
    fn settled(config: &str, block: &str) -> String {
        let mut buf = [0; 4096];
        let once = with_alias(config, block, &mut buf).unwrap().to_owned();
        let mut again = [0; 4096];
        assert_eq!(with_alias(&once, block, &mut again).unwrap(), once);
        once
    }

    #[test]
    fn the_alias_keeps_global_lines_global() {
        let block = "Host td-forge\n    User td-git\n";
        // Lines before the first Host keep applying to every host.
        let global = "# mine\nServerAliveInterval 30\n\nHost a\n  User b\n";
        assert_eq!(settled(global, block), format!("{block}\nHost *\n{global}"));
        let only = "User me\n";
        assert_eq!(settled(only, block), format!("{block}\nHost *\n{only}"));
        // Other spellings of the same block are ours and replaced.
        for old in [
            "Host=td-forge\n  User x\n",
            "Host = td-forge\n  User x\n",
            "host TD-FORGE\n  User x\n",
            "Host \"td-forge\"\n  User x\n",
            "Host td-forge # old\n  User x\n",
        ] {
            assert_eq!(
                settled(&format!("{old}Host=other\n  User y\n"), block),
                format!("{block}\nHost=other\n  User y\n"),
                "{old:?}"
            );
        }
        // A Match block ends ours too.
        assert_eq!(
            settled("Host td-forge\n  User x\nMatch=all\n  User z\n", block),
            format!("{block}\nMatch=all\n  User z\n")
        );
    }

    #[test]
    fn an_unreadable_config_is_never_taken_for_empty() {
        let mut world = World {
            operator: true,
            ..World::default()
        };
        world.unreadable = Some(CONFIG);
        assert_eq!(
            enroll(&mut world, Pin::Operator("operator"), ""),
            Err("cannot read the sandbox's ~/.ssh/config")
        );
        assert!(!world.log.iter().any(|l| l.contains(".ssh/config.td-infra")));
    }

    #[test]
    fn a_public_key_file_holds_one_key() {
        let key = blob([1; 32]);
        assert_eq!(
            public_blob(format!("ssh-ed25519 {key}\n").as_bytes()),
            Some(key.as_str())
        );
        let two = format!("ssh-ed25519 {key} me@host\nssh-ed25519 {key}\n");
        assert_eq!(public_blob(two.as_bytes()), None);
    }
}
