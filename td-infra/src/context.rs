//! A trusted operator owns this private registry. A named context is
//! installed once. The current pointer is a convenience for local use.
use crate::profile::{name, Deployment, Result, RETIRED_PUBLIC};
use crate::providers::gcp::operator::{self, Task};
use crate::signin::Browser;
use core::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use td_alloc::format_into;
use td_json::arena::{Token, Value};
use td_primitives::sha::{Digest, Sha256};

const BAD: &str = "invalid context name";
const IO: &str = "cannot access private context storage";
const OUT: &str = "output failed";
const BUSY: &str = "context busy or lock unavailable";
const MAX: usize = 4096;
const REVIEW: (&str, &str) = ("forge", "review");

fn check_name(id: &str) -> Result<&str> {
    if name(id, 48) {
        Ok(id)
    } else {
        Err(BAD)
    }
}

pub fn path<'b>(base: &str, file: &str, buf: &'b mut [u8]) -> Result<&'b str> {
    format_into(buf, format_args!("{base}/{file}"))
        .ok()
        .filter(|path| path.len() < MAX)
        .ok_or("context path too long")
}

/// `dir`, if it is absolute without dot or empty components.
fn plain(dir: &str) -> Result<&str> {
    let odd = |s| matches!(s, "" | "." | "..");
    if !dir.starts_with('/') || dir.split('/').skip(1).any(odd) {
        return Err("expected an absolute context home without dot or empty components");
    }
    Ok(dir)
}

fn home(buf: &mut [u8]) -> Result<&str> {
    let root = match std::env::var("TD_INFRA_HOME") {
        Ok(dir) => format_into(buf, format_args!("{dir}")).map_err(|_| IO)?,
        Err(std::env::VarError::NotPresent) => {
            // td's `/home` is a link, which the check below refuses.
            let home = std::env::var("HOME").map_err(|_| IO)?;
            let home = fs::canonicalize(plain(&home)?).map_err(|_| IO)?;
            path(home.to_str().ok_or(IO)?, ".td-infra", buf)?
        }
        Err(_) => return Err(IO),
    };
    let root = plain(root)?;
    let uid = fs::metadata("/proc/self").map_err(|_| IO)?.uid();
    td_fs::check_server_ancestors(Path::new(root), uid)
        .map_err(|_| "untrusted context home ancestors")?;
    Ok(root)
}

/// `dir`, locked exclusively to write or shared to read, until the guard
/// drops and unlocks it.
pub(crate) fn directory(dir: &str, write: bool) -> Result<td_fs::HeldLock> {
    td_fs::check_private_dir(Path::new(dir)).map_err(|_| IO)?;
    let f = File::open(dir).map_err(|_| IO)?;
    if write {
        f.try_lock()
    } else {
        f.try_lock_shared()
    }
    .map_err(|_| BUSY)?;
    Ok(td_fs::HeldLock::new(f))
}

pub fn check_file(meta: &fs::Metadata) -> Result<()> {
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || meta.uid() != fs::metadata("/proc/self").map_err(|_| IO)?.uid()
    {
        return Err("expected a private regular file");
    }
    Ok(())
}

pub(crate) fn read<'a>(file: &str, buf: &'a mut [u8], private: bool) -> Result<&'a mut [u8]> {
    let (mut reader, meta) = td_fs::open_real_file(Path::new(file), "configuration")
        .map_err(|_| "cannot open configuration")?;
    if private {
        check_file(&meta)?;
    }
    let n = usize::try_from(meta.len()).map_err(|_| IO)?;
    let bytes = buf.get_mut(..n).ok_or("configuration too long")?;
    reader.read_exact(bytes).map_err(|_| IO)?;
    if reader.read(&mut [0]).ok() != Some(0) {
        return Err("configuration changed");
    }
    Ok(bytes)
}

fn current<'a>(root: &str, buf: &'a mut [u8]) -> Result<&'a str> {
    let mut tmp = [0; MAX];
    let file = path(root, ".current", &mut tmp)?;
    let data =
        read(file, buf, true).map_err(|_| "no usable current context, specify --context NAME")?;
    check_name(std::str::from_utf8(data).map_err(|_| BAD)?)
}

pub(crate) fn load<'a>(
    dir: &str,
    buf: &'a mut [u8],
    tokens: &'a mut [Token],
) -> Result<(Deployment<'a>, [u8; 32])> {
    td_fs::check_private_dir(Path::new(dir)).map_err(|_| IO)?;
    let mut tmp = [0; MAX];
    let bytes = read(path(dir, "context.json", &mut tmp)?, buf, true)?;
    let digest = Sha256::digest(bytes);
    Ok((Deployment::parse(crate::parse(bytes, tokens)?)?, digest))
}

fn each(root: &str, visit: impl FnMut(&str, &Deployment<'_>) -> Result<()>) -> Result<()> {
    each_profile(root, false, visit)
}

/// Visit every registered profile. With `retired_as_set`, visit one that
/// still names the retired public origin as `set-review` would leave it,
/// so a name it publishes still conflicts.
fn each_profile(
    root: &str,
    retired_as_set: bool,
    mut visit: impl FnMut(&str, &Deployment<'_>) -> Result<()>,
) -> Result<()> {
    for entry in fs::read_dir(root).map_err(|_| IO)? {
        let leaf = entry.map_err(|_| IO)?.file_name();
        let id = leaf.to_str().ok_or(BAD)?;
        if id.starts_with('.') {
            continue;
        }
        let mut tmp = [0; MAX];
        let dir = path(root, check_name(id)?, &mut tmp)?;
        let mut bytes = [0; MAX];
        let mut tokens = [Token::EMPTY; 64];
        match load(dir, &mut bytes, &mut tokens) {
            Ok((profile, _)) => visit(id, &profile)?,
            Err(RETIRED_PUBLIC) if retired_as_set => {
                let mut next = [0; MAX];
                let (text, _) = rewritten(dir, REVIEW, None, &mut next)?;
                let mut check = [0; MAX];
                let mut checked = [Token::EMPTY; 64];
                visit(id, &inspect(text.as_bytes(), &mut check, &mut checked)?)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn describe(out: &mut impl Write, id: &str, deployment: &Deployment<'_>) -> Result<()> {
    match deployment {
        Deployment::Forge(p) => writeln!(out,r#"{{"context":"{id}","provider":"gcp","project":"{}","zone":"{}","namespace":"{}","environment":"{}","dns":{}}}"#,p.project(),p.zone(),p.namespace,p.environment,p.dns.is_some()).map_err(|_|OUT),
        Deployment::Mail(p) => crate::providers::azure::describe(out, id, p),
    }
}

// Arena parsing decodes string escapes in place. Persist the original bytes.
fn inspect<'a>(
    data: &[u8],
    copy: &'a mut [u8; MAX],
    tokens: &'a mut [Token],
) -> Result<Deployment<'a>> {
    let bytes = copy.get_mut(..data.len()).ok_or(IO)?;
    bytes.copy_from_slice(data);
    Deployment::parse(crate::parse(bytes, tokens)?)
}

fn create(root: &str, id: &str, source: &str, out: &mut impl Write) -> Result<()> {
    let mut tmp = [0; MAX];
    let dir = path(root, check_name(id)?, &mut tmp)?;
    let mut raw = [0; MAX];
    let data = read(source, &mut raw, false)?;
    let mut copy = [0; MAX];
    let mut tokens = [Token::EMPTY; 64];
    let p = inspect(data, &mut copy, &mut tokens)?;
    each(root, |other, q| {
        if id == other || crate::providers::conflict(&p, q) {
            return Err("context or deployment already registered");
        }
        Ok(())
    })?;
    // Only complete registrations become visible under the registry lock.
    let stage = td_fs::TempDir::new_in(Path::new(root), ".create").map_err(|_| IO)?;
    let mut file = [0; MAX];
    path(dir, "context.json", &mut file)?;
    let dest = path(stage.to_str().ok_or(IO)?, "context.json", &mut file)?;
    td_fs::replace(Path::new(dest), data, 0o600).map_err(|_| IO)?;
    fs::rename(stage.path(), dir).map_err(|_| IO)?;
    File::open(root)
        .and_then(|f| f.sync_all())
        .map_err(|_| IO)?;
    describe(out, id, &p)
}

fn attach_dns(root: &str, id: &str, zone: &str, out: &mut impl Write) -> Result<()> {
    let mut tmp = [0; MAX];
    let dir = path(root, check_name(id)?, &mut tmp)?;
    let _lock = directory(dir, true)?;
    let mut file = [0; MAX];
    let dest = path(dir, "context.json", &mut file)?;
    let mut raw = [0; MAX];
    let data = read(dest, &mut raw, true)?;
    let mut next = [0; MAX];
    let mut tokens = [Token::EMPTY; 64];
    let old = inspect(data, &mut next, &mut tokens)?.forge()?;
    if old.environment != "production" || old.dns.is_some() {
        return Err("expected a production context without DNS");
    }
    let original = std::str::from_utf8(data).map_err(|_| IO)?;
    let prefix = original.trim_end().strip_suffix('}').ok_or(IO)?;
    let mut field = [0; 128];
    let field = crate::providers::cloudflare::attachment(zone, &mut field)?;
    // Preserve the original settings byte for byte, including JSON escapes.
    let text = format_into(&mut next, format_args!("{prefix},{field}}}\n"))
        .map_err(|_| "profile too long to add DNS")?;
    let profile = inspect(text.as_bytes(), &mut raw, &mut tokens)?;
    each(root, |other, registered| {
        if id != other && crate::providers::conflict(&profile, registered) {
            return Err("context or deployment already registered");
        }
        Ok(())
    })?;
    td_fs::replace(Path::new(dest), text.as_bytes(), 0o600).map_err(|_| IO)?;
    describe(out, id, &profile)
}

/// The registered profile with one field of its deployment `section` set
/// and any retired `public` member of a forge dropped. Members keep their
/// values and come out in the parser's key order.
struct Rewrite<'a> {
    root: Value<'a>,
    section: &'a str,
    field: &'a str,
    value: &'a str,
}

impl fmt::Display for Rewrite<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_char('{')?;
        for (index, (key, value)) in self.root.as_object().ok_or(fmt::Error)?.enumerate() {
            if index != 0 {
                f.write_char(',')?;
            }
            td_json::write_escaped(key, f)?;
            f.write_char(':')?;
            if key != self.section {
                value.write_json(f)?;
                continue;
            }
            f.write_char('{')?;
            let mut first = true;
            for (name, field) in value.as_object().ok_or(fmt::Error)? {
                if (key, name) == ("forge", "public") {
                    continue;
                }
                if !first {
                    f.write_char(',')?;
                }
                first = false;
                td_json::write_escaped(name, f)?;
                f.write_char(':')?;
                if name == self.field {
                    td_json::write_escaped(self.value, f)?;
                } else {
                    field.write_json(f)?;
                }
            }
            f.write_char('}')?;
        }
        f.write_char('}')
    }
}

/// The stored profile with `field` of `section` set to `value`, or kept
/// without one, and any retired `public` dropped, and whether that changes
/// nothing.
fn rewritten<'a>(
    dir: &str,
    (section, field): (&str, &str),
    value: Option<&str>,
    next: &'a mut [u8; MAX],
) -> Result<(&'a str, bool)> {
    let mut file = [0; MAX];
    let dest = path(dir, "context.json", &mut file)?;
    let mut raw = [0; MAX];
    let data = read(dest, &mut raw, true)?;
    let mut copy = [0; MAX];
    let bytes = copy.get_mut(..data.len()).ok_or(IO)?;
    bytes.copy_from_slice(data);
    let mut tokens = [Token::EMPTY; 64];
    let root = crate::parse(bytes, &mut tokens)?;
    let deployment = root
        .get(section)
        .ok_or("this context holds another kind of deployment")?;
    let old = crate::profile::field(deployment, field)?;
    let value = value.unwrap_or(old);
    let unchanged = deployment.get("public").is_none() && old == value;
    let rewrite = Rewrite {
        root,
        section,
        field,
        value,
    };
    let text = format_into(next, format_args!("{rewrite}\n"))
        .map_err(|_| "profile too long to change that field")?;
    Ok((text, unchanged))
}

/// Set one field of a registered deployment.
fn set(root: &str, id: &str, at: (&str, &str), value: &str, out: &mut impl Write) -> Result<()> {
    let mut tmp = [0; MAX];
    let dir = path(root, check_name(id)?, &mut tmp)?;
    let _lock = directory(dir, true)?;
    let mut next = [0; MAX];
    let (text, unchanged) = rewritten(dir, at, Some(value), &mut next)?;
    let mut check = [0; MAX];
    let mut checked = [Token::EMPTY; 64];
    let profile = inspect(text.as_bytes(), &mut check, &mut checked)?;
    each_profile(root, true, |other, registered| {
        if id != other && crate::providers::conflict(&profile, registered) {
            return Err("context or deployment already registered");
        }
        Ok(())
    })?;
    if !unchanged {
        let mut file = [0; MAX];
        let dest = path(dir, "context.json", &mut file)?;
        td_fs::replace(Path::new(dest), text.as_bytes(), 0o600).map_err(|_| IO)?;
    }
    describe(out, id, &profile)
}

fn manage(root: &str, args: &[&str], out: &mut impl Write) -> Result<()> {
    let create_new = matches!(args, ["create", _, _]);
    if create_new {
        td_fs::private_dir(Path::new(root)).map_err(|_| IO)?;
    }
    let _lock = directory(
        root,
        create_new
            || matches!(
                args,
                ["use", _] | ["attach-dns" | "set-review" | "set-image", ..]
            ),
    )?;
    let mut buf = [0; 48];
    let id = match args {
        ["create", id, file] => return create(root, id, file, out),
        ["attach-dns", id, "cloudflare", zone] => return attach_dns(root, id, zone, out),
        ["set-review", id, host] => return set(root, id, REVIEW, host, out),
        ["set-image", id, image] => return set(root, id, ("mail", "image"), image, out),
        ["list"] => return each(root, |id, p| describe(out, id, p)),
        ["use" | "show", id] => check_name(id)?,
        ["show"] => current(root, &mut buf)?,
        _ => return Err("invalid context operation"),
    };
    let mut tmp = [0; MAX];
    let mut data = [0; MAX];
    let mut tokens = [Token::EMPTY; 64];
    let (p, _) = load(path(root, id, &mut tmp)?, &mut data, &mut tokens)?;
    if matches!(args, ["use", _]) {
        let dst = path(root, ".current", &mut tmp)?;
        td_fs::replace(Path::new(dst), id.as_bytes(), 0o600).map_err(|_| IO)?;
    }
    describe(out, id, &p)
}

pub fn offline(file: &str, op: &str, rest: &[&str], out: &mut impl Write) -> Result<()> {
    let mut raw = [0; MAX];
    let mut tokens = [Token::EMPTY; 64];
    let deployment = Deployment::parse(crate::parse(read(file, &mut raw, false)?, &mut tokens)?)?;
    match &deployment {
        Deployment::Forge(p) => crate::operation(p, op, rest, out),
        Deployment::Mail(p) => crate::providers::azure::offline(p, op, rest, out),
    }
}

pub fn run(args: &[&str], out: &mut impl Write) -> Result<()> {
    let mut base = [0; MAX];
    let root = home(&mut base)?;
    if let ["context", admin @ ..] = args {
        return manage(root, admin, out);
    }
    let registry = directory(root, false)?;
    let mut saved = [0; 48];
    let (id, explicit, words) = match args {
        ["--context", id, rest @ ..] => (check_name(id)?, true, rest),
        _ => (current(root, &mut saved)?, false, args),
    };
    // A command that signs in may say where its page opens.
    let (browser, words) = match words {
        ["--browser", mode, rest @ ..] if explicit => (Some(Browser::parse(mode)?), rest),
        _ => (None, words),
    };
    if browser.is_some() && !signs_in(words) {
        return Err("--browser applies only to a command that signs in");
    }
    let browser = browser.unwrap_or(Browser::Auto);
    let mut tmp = [0; MAX];
    let dir = path(root, id, &mut tmp)?;
    if explicit && words == ["operator-logout"] {
        // Logout must reach a busy session, even if the profile is damaged.
        td_fs::check_private_dir(Path::new(dir)).map_err(|_| IO)?;
        drop(registry);
        return crate::providers::gcp::operator::session::logout(dir, out);
    }
    let write = matches!(
        words,
        ["apply" | "login" | "logout", ..]
            | ["agent", "--allow-provision", ..]
            | ["enroll", "forge", "--apply", ..]
    );
    let _lock = directory(dir, write)?;
    drop(registry);
    let mut bytes = [0; MAX];
    let mut tokens = [Token::EMPTY; 64];
    let (deployment, digest) = load(dir, &mut bytes, &mut tokens)?;
    let p = match deployment {
        Deployment::Forge(p) => p,
        Deployment::Mail(p) => {
            let session = crate::providers::azure::Session {
                dir,
                id,
                explicit,
                browser,
            };
            return crate::providers::azure::run(&p, words, &session, out);
        }
    };
    if write && p.environment == "production" && !explicit {
        return Err("production changes require --context NAME");
    }
    if let ["enroll", "forge", rest @ ..] = words {
        return crate::enroll::run(p.review(), rest, out);
    }
    if matches!(
        words,
        ["operator-session" | "operator-status", ..]
            | ["inventory", "forge", "--session"]
            | ["apply", "forge", "teardown", "--session", _]
            | ["apply", "bootstrap", "--session", _]
    ) {
        if !explicit {
            return Err("operator session requires --context NAME");
        }
        return crate::providers::gcp::operator::session::run(
            dir, _lock, &p, digest, words, browser, out,
        );
    }
    if let ["agent", policy @ ..] = words {
        if !explicit {
            return Err("agent access requires --context NAME");
        }
        return crate::agent::serve(&p, dir, policy, out);
    }
    if matches!(words, ["login", _] | ["logout"]) {
        if !explicit {
            return Err("session changes require --context NAME");
        }
        return crate::google::session(dir, id, &p, words.get(1).copied(), browser, out);
    }
    if let ["plan", "bootstrap", user] | ["apply", "bootstrap", _, user] = words {
        if !explicit {
            return Err("bootstrap requires --context NAME");
        }
        return match words {
            ["apply", _, client, _] => {
                operator::run(&p, Some((client, browser)), Task::Bootstrap(user), out)
            }
            _ => operator::plan(&p, user, out),
        };
    }
    if let ["inventory", "forge", client] | ["apply", "forge", "teardown", client, _] = words {
        if !explicit {
            return Err("cleanup requires --context NAME");
        }
        let confirm = Task::Cleanup(words.get(4).copied());
        return operator::run(&p, Some((client, browser)), confirm, out);
    }
    let ops: &[&str] = match words {
        [op @ ("plan" | "package" | "exchange" | "preflight" | "certificates"), "forge", rest @ ..]
            if !matches!(
                words,
                ["preflight", "forge"] | ["preflight", "forge", "dns"]
            ) =>
        {
            return crate::operation(&p, op, rest, out)
        }
        ["apply", "forge"] => &["provision"],
        ["apply", "forge", "schedule"] => &["schedule"],
        ["schedule-status", "forge"] => &["schedule-status"],
        ["apply", "forge", op @ ("upload" | "publish" | "snapshot" | "recover"), arg] => {
            &[*op, *arg]
        }
        ["apply", "forge", "recover-daily", _, _, _, _] => words.get(2..).ok_or(BAD)?,
        ["status", "forge"] => &["status"],
        ["preflight", "forge"] => &["preflight"],
        ["preflight", "forge", "dns"] => &["preflight", "dns"],
        ["verify-upload", "forge", arg] => &["verify-upload", *arg],
        _ => return Err("invalid operation, see --help"),
    };
    crate::providers::gcp::cloud::run(&p, dir, ops, out)
}

/// Whether `words` asks for consent in the browser: a login, a session's
/// start, a mail server's bootstrap, or a forge's bootstrap or cleanup
/// command given a desktop client file.
fn signs_in(words: &[&str]) -> bool {
    match words {
        ["login"] | ["login", _] | ["operator-session", ..] | ["apply", "bootstrap", _] => true,
        ["apply", "bootstrap", client, _]
        | ["inventory", "forge", client]
        | ["apply", "forge", "teardown", client, _] => *client != "--session",
        _ => false,
    }
}

pub fn helper(buf: &mut [u8]) -> Result<&str> {
    match std::env::var("TD_INFRA_NET") {
        Ok(s) if Path::new(&s).is_absolute() => {
            format_into(buf, format_args!("{s}")).map_err(|_| IO)
        }
        Err(std::env::VarError::NotPresent) => Ok("/bin/td-net"),
        _ => Err("expected absolute TD_INFRA_NET"),
    }
}

/// Whether a file was written less than `seconds` ago, and not in the
/// future.
pub fn younger(file: &str, seconds: u64) -> bool {
    fs::symlink_metadata(file)
        .and_then(|meta| meta.modified())
        .and_then(|time| time.elapsed().map_err(std::io::Error::other))
        .is_ok_and(|age| age.as_secs() < seconds)
}

pub fn credential<'a>(dir: &str, leaf: &str, buf: &'a mut [u8]) -> Result<&'a str> {
    let file = path(dir, leaf, buf)?;
    let meta = fs::symlink_metadata(file).map_err(|_| "missing credential in selected context")?;
    check_file(&meta)?;
    if matches!(leaf, "gcp.token" | "azure.token") && !younger(file, 3300) {
        return Err("stale credential, repeat login");
    }
    Ok(file)
}

#[cfg(test)]
#[test]
fn path_reserves_the_terminator() {
    let mut buf = [0; MAX];
    let bytes = [b'a'; MAX - 3];
    let base = std::str::from_utf8(&bytes).unwrap_or_default();
    assert!(path(base, "x", &mut buf).is_ok());
    assert!(path(base, "xx", &mut buf).is_err());
}

/// A child holding a copy of a context's lock descriptor, as one forked
/// meanwhile does until it execs, leaves the context free once the
/// command's guard drops.
#[cfg(test)]
#[test]
fn a_dropped_context_lock_is_free_while_a_child_shares_it() -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let tree = td_fs::TempDir::new("infra-context-lock")?;
    let dir = tree
        .path()
        .to_str()
        .ok_or(std::io::ErrorKind::InvalidInput)?;
    let held = directory(dir, true).map_err(std::io::Error::other)?;
    let mut child = Command::new("sleep")
        .arg("60")
        .stdin(held.try_clone()?)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let busy = directory(dir, false).map(drop);
    drop(held);
    let again = directory(dir, true).map(drop);
    // The child still holds its copy: the lock was free all the same.
    let alive = child.try_wait().map(|status| status.is_none());
    let _ = child.kill();
    child.wait()?;
    assert_eq!(busy, Err(BUSY));
    assert!(alive?);
    again.map_err(std::io::Error::other)
}
