//! The installed-image workspace-account oracle. No model or credentials
//! are used: it drives the UI's Bench and deletion and CLI review staging.

use crate::workspace_slot::{error_in, io_error};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
fn joined(admission: &td_alloc::Alloc, base: &Path, name: &str) -> Result<PathBuf, String> {
    crate::workspace_slot::joined_in(admission, base, name).map_err(|e| io_error(admission, e))
}
use crate::host::{Call, Client, Up};
use crate::store::{Conversation, Id, Role, StateDir};

pub const MARKER: &str = crate::workload_accounts::WORKSPACE_ORACLE_MARKER;

fn need(admission: &td_alloc::Alloc, ok: bool, why: &'static str) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(error_in(admission, why))
    }
}
fn string(admission: &td_alloc::Alloc, text: &str) -> Result<String, String> {
    td_alloc::string_in(admission, text).map_err(|_| String::new())
}
fn path<'a>(admission: &td_alloc::Alloc, path: &'a Path) -> Result<&'a str, String> {
    path.to_str()
        .ok_or_else(|| error_in(admission, "oracle path is not UTF-8"))
}
fn words(admission: &td_alloc::Alloc, values: &[&str]) -> Result<Vec<String>, String> {
    let mut out = td_alloc::with_capacity_in(admission, values.len()).map_err(|_| String::new())?;
    for value in values {
        td_alloc::push_in(admission, &mut out, string(admission, value)?)
            .map_err(|_| String::new())?;
    }
    Ok(out)
}

pub fn run(admission: &td_alloc::Alloc) -> Result<(), String> {
    let cmdline = proc_text(admission, "/proc/cmdline")?;
    if !cmdline
        .split_whitespace()
        .any(|word| word == "td.autotest=1")
    {
        return Ok(());
    }
    need(
        admission,
        crate::workspace_slot::product().map_err(|e| io_error(admission, e))?,
        "workspace oracle needs installed td",
    )?;
    need(
        admission,
        fs::metadata("/proc/self")
            .map_err(|e| io_error(admission, e))?
            .uid()
            == 1000,
        "workspace oracle needs the human account",
    )?;
    let home =
        fs::canonicalize(std::env::var_os("HOME").ok_or_else(|| error_in(admission, "no HOME"))?)
            .map_err(|e| io_error(admission, e))?;
    let fixture =
        td_fs::TempDir::new_in(&home, "workspace-oracle").map_err(|e| io_error(admission, e))?;
    let first = joined(admission, fixture.path(), "first")?;
    let second = joined(admission, fixture.path(), "second")?;
    for dir in [&first, &second] {
        fs::create_dir(dir).map_err(|e| io_error(admission, e))?;
    }
    let secret = joined(admission, fixture.path(), "ungranted")?;
    fs::write(&secret, b"world readable but ungranted").map_err(|e| io_error(admission, e))?;
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o644))
        .map_err(|e| io_error(admission, e))?;
    let state = StateDir::from_env(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))?;
    state.ensure()?;
    let a = Id::random()?;
    let b = Id::random()?;
    // These are real conversation records, owned and deleted through the
    // production store. The only temporary grant trees have TempDir owners.
    let result = exercise(admission, &state, &a, &b, &first, &second, &secret)
        .and_then(|()| reviews(admission, fixture.path(), &secret, &state, &a));
    let clean_a = state.delete(&a);
    let clean_b = state.delete(&b);
    result?;
    need(
        admission,
        clean_a?.is_none() && clean_b?.is_none(),
        "workspace oracle cleanup did not finish",
    )?;
    writeln!(std::io::stdout().lock(), "{MARKER}").map_err(|e| io_error(admission, e))
}

fn reviews(
    admission: &td_alloc::Alloc,
    fixture: &Path,
    secret: &Path,
    state: &StateDir,
    conversation: &Id,
) -> Result<(), String> {
    let source = joined(admission, fixture, "review-source")?;
    fs::create_dir(&source).map_err(|e| io_error(admission, e))?;
    fs::write(joined(admission, &source, "file")?, b"review fixture\n")
        .map_err(|e| io_error(admission, e))?;
    let git = crate::repo::host_git()?;
    for args in [
        &["init"][..],
        &["add", "file"][..],
        &[
            "-c",
            "user.name=Oracle",
            "-c",
            "user.email=oracle@invalid",
            "commit",
            "-m",
            "fixture",
        ][..],
    ] {
        crate::git::run(
            std::process::Command::new(&git)
                .current_dir(&source)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args),
            4096,
            Duration::from_secs(20),
        )
        .map_err(|e| error_in(admission, e))?;
    }
    // A dummy credential in a separate tree, never a real API key.
    let credentials = joined(admission, fixture, "credentials")?;
    td_fs::private_dir(&credentials).map_err(|e| io_error(admission, e))?;
    let key = joined(admission, &credentials, "key")?;
    fs::write(&key, b"not-an-api-key").map_err(|e| io_error(admission, e))?;
    // The GUI's /review imports into this exact reserved conversation
    // path; testing only a source directly under HOME misses its grant.
    let stage = state.review_stage(conversation);
    td_fs::private_dir(&stage).map_err(|e| io_error(admission, e))?;
    let staged = joined(admission, &stage, "review.git")?;
    crate::git::run(
        std::process::Command::new(&git)
            .args(["clone", "--bare", "--shared"])
            .arg(&source)
            .arg(&staged),
        4096,
        Duration::from_secs(20),
    )
    .map_err(|e| error_in(admission, e))?;
    let mut first = crate::review_workspace::Workspace::prepare(&source, "HEAD", &[], &key)?;
    let mut second = crate::review_workspace::Workspace::prepare(&staged, "HEAD", &[], &key)?;
    let first_uid = review_probe(admission, &first, &key, secret)?;
    need(
        admission,
        first_uid != review_probe(admission, &second, &key, secret)?,
        "reviews shared an account",
    )?;
    let read = td_alloc::format_in(
        admission,
        format_args!(
            "{{\"path\":{}}}",
            td_json::Json::Str(
                joined(admission, &first.checkout, "file")?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| error_in(admission, "oracle path is not UTF-8"))?
            ),
        ),
    )
    .map_err(|_| String::new())?;
    need(
        admission,
        first.call("read_file", &read)?.contains("review fixture"),
        "review tool did not read its checkout",
    )?;
    for tree in
        crate::workspace_slot::review_storage(admission).map_err(|e| io_error(admission, e))?
    {
        let log = joined(admission, &tree, "forbidden-trace")?;
        let options = crate::review::Options {
            log_dir: Some(log),
            ..Default::default()
        };
        match crate::review_log::Journal::create(admission, &options, "oracle", &key) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => (),
            Err(e) => return Err(io_error(admission, e)),
            Ok(_) => {
                return Err(error_in(
                    admission,
                    "trace admitted disposable review storage",
                ))
            }
        }
        if let Some(log) = options.log_dir {
            need(
                admission,
                !log.try_exists().map_err(|e| io_error(admission, e))?,
                "trace refusal left disposable files",
            )?;
        }
    }
    first.cleanup()?;
    let old_root = std::mem::take(&mut first.root);
    need(
        admission,
        !old_root.try_exists().map_err(|e| io_error(admission, e))?,
        "review cleanup retained staging",
    )?;
    drop(first); // Release the slot lock only after cleanup.
    let mut reused = crate::review_workspace::Workspace::prepare(&source, "HEAD", &[], &key)?;
    need(
        admission,
        reused.root == old_root && review_probe(admission, &reused, &key, secret)? == first_uid,
        "review slot was not reused empty",
    )?;
    reused.cleanup()?;
    second.cleanup()?;
    let mut file =
        fs::File::open(joined(admission, &source, "file")?).map_err(|e| io_error(admission, e))?;
    let expected = b"review fixture\n";
    let mut contents = [0u8; b"review fixture\n".len() + 1];
    let read = std::io::copy(
        &mut Read::by_ref(&mut file).take(contents.len() as u64),
        &mut contents.as_mut_slice(),
    )
    .map_err(|e| io_error(admission, e))?;
    need(
        admission,
        contents.get(..read as usize) == Some(expected.as_slice()),
        "review changed its source",
    )?;
    let mut pid = [0; 10];
    let pid = td_alloc::format_into(&mut pid, format_args!("{}", std::process::id()))
        .map_err(|_| String::new())?;
    let refused = std::process::Command::new("/bin/td-jail")
        .args(["--workspace", pid, "/nonexistent-workspace-spec"])
        .output()
        .map_err(|e| io_error(admission, e))?;
    need(
        admission,
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("ledger account"),
        "td-jail admitted the human workspace caller",
    )
}

fn review_probe(
    admission: &td_alloc::Alloc,
    review: &crate::review_workspace::Workspace,
    key: &Path,
    secret: &Path,
) -> Result<u32, String> {
    let policy = review
        .policy(admission)
        .map_err(|e| io_error(admission, e))?;
    let account = policy
        .account
        .as_ref()
        .ok_or_else(|| error_in(admission, "review bypassed root"))?;
    need(
        admission,
        account.name().starts_with("review-"),
        "review used the conversation pool",
    )?;
    let repository = policy
        .read
        .get(1)
        .ok_or_else(|| error_in(admission, "review lacks repository"))?;
    let stream = account
        .launch(
            admission,
            &policy,
            &words(
                admission,
                &[
                    "workspace-probe",
                    "review",
                    path(admission, &review.checkout)?,
                    path(admission, repository)?,
                    path(admission, &review.scratch)?,
                    path(admission, key)?,
                    path(admission, secret)?,
                ],
            )?,
        )
        .map_err(|e| io_error(admission, e))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .map_err(|e| io_error(admission, e))?;
    read_review_uid(admission, stream)
}

fn read_review_uid(admission: &td_alloc::Alloc, stream: impl Read) -> Result<u32, String> {
    let mut reply = [0u8; 32];
    let count = std::io::copy(&mut stream.take(32), &mut reply.as_mut_slice())
        .map_err(|e| io_error(admission, e))?;
    need(admission, count < 32, "review probe said too much")?;
    output_uid(
        admission,
        reply.get(..count as usize).ok_or_else(String::new)?,
    )
}

fn output_uid(admission: &td_alloc::Alloc, bytes: &[u8]) -> Result<u32, String> {
    std::str::from_utf8(bytes)
        .map_err(|e| error_in(admission, e))?
        .trim()
        .parse()
        .map_err(|e| error_in(admission, e))
}

fn exercise(
    admission: &td_alloc::Alloc,
    state: &StateDir,
    a: &Id,
    b: &Id,
    first: &Path,
    second: &Path,
    secret: &Path,
) -> Result<(), String> {
    let wa = crate::workspace::Workspace::Directory(PathBuf::from(string(
        admission,
        path(admission, first)?,
    )?));
    let wb = crate::workspace::Workspace::Directory(PathBuf::from(string(
        admission,
        path(admission, second)?,
    )?));
    let (ca, _) = Conversation::create(state, a, Role::Conversation, Some(wa), Duration::ZERO)?;
    let (cb, _) = Conversation::create(state, b, Role::Conversation, Some(wb), Duration::ZERO)?;
    let wa = ca
        .meta()
        .workspace
        .as_ref()
        .ok_or_else(|| error_in(admission, "missing first workspace"))?;
    let wb = cb
        .meta()
        .workspace
        .as_ref()
        .ok_or_else(|| error_in(admission, "missing second workspace"))?;
    let mut ba = crate::bench::Bench::default();
    let mut bb = crate::bench::Bench::default();
    ba.prepare(wa, state, a, &[], &[], None)?;
    bb.prepare(wb, state, b, &[], &[], None)?;
    let aa = crate::workspace_slot::ensure_in(admission, state, a)?
        .ok_or_else(|| error_in(admission, "first workspace bypassed root"))?;
    let ab = crate::workspace_slot::ensure_in(admission, state, b)?
        .ok_or_else(|| error_in(admission, "second workspace bypassed root"))?;
    let (pa, _) = crate::workspace::policy(wa, state, a, &[], &[])?;
    need(
        admission,
        aa.name() != ab.name(),
        "two conversations shared an account",
    )?;
    let ua = probe(admission, &mut ba, first, second, secret, "fresh")?;
    let ub = probe(admission, &mut bb, second, first, secret, "fresh")?;
    need(admission, ua != ub, "two slots launched as the same uid")?;
    need(
        admission,
        fs::metadata(joined(admission, first, "probe")?)
            .map_err(|e| io_error(admission, e))?
            .uid()
            == 1000,
        "idmapped write was not the human's on disk",
    )?;
    let again = crate::workspace_slot::ensure_in(admission, state, a)?
        .ok_or_else(|| error_in(admission, "lost persistent slot"))?;
    need(
        admission,
        again == aa,
        "reopening a conversation changed its account",
    )?;
    need(
        admission,
        probe(admission, &mut ba, first, second, secret, "reopen")? == ua,
        "reopened slot changed its ledger uid",
    )?;

    // An entry which ignores its channel must end when that channel is
    // closed, independently of the tool host's cooperative cancellation.
    let mut held = aa
        .launch(
            admission,
            &pa,
            &words(admission, &["workspace-probe", "hold"])?,
        )
        .map_err(|e| io_error(admission, e))?;
    held.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| io_error(admission, e))?;
    let mut ready = [0; 8];
    held.read_exact(&mut ready)
        .map_err(|e| io_error(admission, e))?;
    need(
        admission,
        &ready == b"holding\n",
        "nonreading entry did not start",
    )?;
    held.shutdown(std::net::Shutdown::Write)
        .map_err(|e| io_error(admission, e))?;
    let mut byte = [0];
    need(
        admission,
        held.read(&mut byte).map_err(|e| io_error(admission, e))? == 0,
        "root did not end the nonreading entry",
    )?;
    drop(held);
    drop(ba);
    drop(bb);
    // Root may still be releasing views just after it closes the socket.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match crate::workspace_slot::delete_in(admission, state, a) {
            Ok(()) => break,
            Err(why) if !why.is_empty() && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(why) => return Err(why),
        }
    }
    // Same conversation obtains the freed slot afresh; neither its home
    // nor any of its persistent scratch may carry the old instance's data.
    let mut fresh = crate::bench::Bench::default();
    let policy = fresh.prepare(wa, state, a, &[], &[], None)?;
    need(
        admission,
        policy
            .account
            .as_ref()
            .is_some_and(|account| account.name() == aa.name()),
        "emptied slot was not reused",
    )?;
    need(
        admission,
        probe(admission, &mut fresh, first, second, secret, "fresh")? == ua,
        "slot reuse changed its ledger uid",
    )?;
    drop(fresh);
    Ok(())
}

fn probe(
    admission: &td_alloc::Alloc,
    bench: &mut crate::bench::Bench,
    own: &Path,
    other: &Path,
    secret: &Path,
    mode: &str,
) -> Result<u32, String> {
    let args = words(
        admission,
        &[
            "workspace-probe",
            mode,
            path(admission, own)?,
            path(admission, other)?,
            path(admission, secret)?,
        ],
    )?;
    let call = Call::Serve {
        program: string(admission, "/opt/workspace/bin/td-agent")?,
        args,
        workdir: None,
    };
    let mut client = bench.take(&call, 0)?;
    run_call(admission, &mut client, call)
}

fn append_output(
    admission: &td_alloc::Alloc,
    output: &mut [u8; 1024],
    used: usize,
    bytes: &[u8],
) -> Result<usize, String> {
    let end = used
        .checked_add(bytes.len())
        .ok_or_else(|| error_in(admission, "probe said too much"))?;
    output
        .get_mut(used..end)
        .ok_or_else(|| error_in(admission, "probe said too much"))?
        .copy_from_slice(bytes);
    Ok(end)
}

fn run_call(admission: &td_alloc::Alloc, client: &mut Client, call: Call) -> Result<u32, String> {
    let id = client.call(call)?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut output = [0; 1024];
    let mut used = 0usize;
    while Instant::now() < deadline {
        match client.next_reply(Duration::from_millis(50)) {
            Some(Ok(Up::RawOutput { id: got, bytes })) if got == id => {
                used = append_output(admission, &mut output, used, &bytes)?;
            }
            Some(Ok(Up::Done { id: got, outcome })) if got == id => {
                let done = outcome?;
                need(
                    admission,
                    done.text == "exit status 0",
                    "workspace probe failed",
                )?;
                return output_uid(admission, output.get(..used).ok_or_else(String::new)?);
            }
            Some(Err(why)) => return Err(why),
            _ => {}
        }
    }
    Err(error_in(admission, "workspace probe timed out"))
}

/// An unprivileged entry used only by the image oracle. It gets no new
/// authority: its caller supplies paths subject to the ordinary jail.
pub fn inside(admission: &td_alloc::Alloc, args: &[String]) -> Result<(), String> {
    match args {
        [mode, checkout, repository, scratch, key, secret] if mode == "review" => {
            let uid = fs::metadata("/proc/self")
                .map_err(|e| io_error(admission, e))?
                .uid();
            need(
                admission,
                (98304..=131071).contains(&uid),
                "review runs as the human",
            )?;
            need(
                admission,
                fs::read(key).is_err() && fs::read(secret).is_err(),
                "review read an ungranted credential or file",
            )?;
            need(
                admission,
                fs::write(joined(admission, Path::new(checkout), "file")?, b"changed").is_err()
                    && fs::write(
                        joined(admission, Path::new(repository), "config")?,
                        b"changed",
                    )
                    .is_err(),
                "review source or metadata is writable",
            )?;
            let marker = joined(admission, Path::new(scratch), "review-marker")?;
            need(
                admission,
                !marker.try_exists().map_err(|e| io_error(admission, e))?,
                "review reused dirty scratch",
            )?;
            fs::write(marker, b"private").map_err(|e| io_error(admission, e))?;
            let home = PathBuf::from(
                std::env::var_os("HOME").ok_or_else(|| error_in(admission, "no review home"))?,
            );
            let marker = joined(admission, &home, "review-marker")?;
            need(
                admission,
                !marker.try_exists().map_err(|e| io_error(admission, e))?,
                "review reused dirty home",
            )?;
            fs::write(marker, b"private").map_err(|e| io_error(admission, e))?;
            network_devices(admission, &proc_text(admission, "/proc/net/dev")?, true)?;
            offline_routes(
                admission,
                &proc_text(admission, "/proc/net/route")?,
                &proc_text(admission, "/proc/net/ipv6_route")?,
            )?;
            writeln!(std::io::stdout().lock(), "{uid}").map_err(|e| io_error(admission, e))
        }
        [mode] if mode == "offline-network" || mode == "host-network" => {
            let offline = mode == "offline-network";
            network_devices(admission, &proc_text(admission, "/proc/net/dev")?, offline)?;
            if offline {
                offline_routes(
                    admission,
                    &proc_text(admission, "/proc/net/route")?,
                    &proc_text(admission, "/proc/net/ipv6_route")?,
                )?;
            }
            Ok(())
        }
        [hold] if hold == "hold" => {
            std::io::stdout()
                .write_all(b"holding\n")
                .map_err(|e| io_error(admission, e))?;
            loop {
                std::thread::park();
            }
        }
        [mode, own, other, secret] if mode == "fresh" || mode == "reopen" => {
            let uid = fs::metadata("/proc/self")
                .map_err(|e| io_error(admission, e))?
                .uid();
            need(
                admission,
                (98304..=131071).contains(&uid),
                "workspace still runs as the human",
            )?;
            need(
                admission,
                fs::read_dir(other).is_err() && fs::read(secret).is_err(),
                "workspace reached an ungranted directory or file",
            )?;
            let home = PathBuf::from(
                std::env::var_os("HOME").ok_or_else(|| error_in(admission, "no private home"))?,
            );
            let home_marker = joined(admission, &home, "oracle-marker")?;
            for marker in [
                home_marker.as_path(),
                Path::new("/tmp/oracle-marker"),
                Path::new("/var/tmp/oracle-marker"),
                Path::new("/dev/shm/oracle-marker"),
                Path::new("/run/oracle-marker"),
            ] {
                if mode == "fresh" {
                    need(
                        admission,
                        !marker.try_exists().map_err(|e| io_error(admission, e))?,
                        "fresh slot contains old home or scratch contents",
                    )?;
                    fs::write(marker, b"private").map_err(|e| io_error(admission, e))?;
                } else {
                    let mut contents = [0; 7];
                    fs::File::open(marker)
                        .and_then(|mut file| file.read_exact(&mut contents))
                        .map_err(|e| io_error(admission, e))?;
                    need(
                        admission,
                        &contents == b"private",
                        "reopening lost private home or scratch contents",
                    )?;
                }
            }
            fs::write(
                joined(admission, Path::new(own), "probe")?,
                b"written through the view",
            )
            .map_err(|e| io_error(admission, e))?;
            writeln!(std::io::stdout().lock(), "{uid}").map_err(|e| io_error(admission, e))
        }
        _ => Err(error_in(admission, "invalid workspace probe arguments")),
    }
}

fn proc_text(admission: &td_alloc::Alloc, path: &str) -> Result<String, String> {
    const LIMIT: usize = 1024 * 1024;
    let failed = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::OutOfMemory {
            String::new()
        } else {
            error_in(admission, format_args!("{path}: {e}"))
        }
    };
    let file = fs::File::open(path).map_err(failed)?;
    let mut file = file.take((LIMIT + 1) as u64);
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let n = match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(failed(e)),
        };
        if n > LIMIT - bytes.len() {
            return Err(error_in(
                admission,
                format_args!("{path} exceeds {LIMIT} bytes"),
            ));
        }
        let part = chunk.get(..n).ok_or_else(String::new)?;
        td_alloc::extend_from_slice_in(admission, &mut bytes, part).map_err(|_| String::new())?;
    }
    String::from_utf8(bytes).map_err(|e| error_in(admission, e))
}

/// A new network namespace may contain Linux's inert default SIT tunnel.
/// It is not a host interface: offline admits only zero counters for it,
/// then checks both routing tables too. Host mode must find another link.
fn network_devices(admission: &td_alloc::Alloc, text: &str, offline: bool) -> Result<(), String> {
    let mut lo = false;
    let mut sit = false;
    let mut external = false;
    for line in text.lines().skip(2) {
        let (name, counters) = line
            .split_once(':')
            .ok_or_else(|| error_in(admission, "malformed network device"))?;
        match name.trim() {
            "lo" if !lo => lo = true,
            "sit0" if !sit => {
                sit = true;

                need(
                    admission,
                    !offline
                        || (counters.split_ascii_whitespace().count() == 16
                            && counters.split_ascii_whitespace().all(|n| n == "0")),
                    "offline SIT tunnel has traffic",
                )?;
            }
            "lo" | "sit0" => return Err(error_in(admission, "duplicate network device")),
            _ => external = true,
        }
    }
    need(
        admission,
        lo && external != offline,
        "network namespace has the wrong interfaces",
    )
}

fn offline_routes(admission: &td_alloc::Alloc, ipv4: &str, ipv6: &str) -> Result<(), String> {
    need(
        admission,
        ipv4.lines()
            .next()
            .is_some_and(|line| line.starts_with("Iface")),
        "missing IPv4 route header",
    )?;
    for line in ipv4.lines().skip(1) {
        need(
            admission,
            line.split_ascii_whitespace().count() == 11
                && line.split_ascii_whitespace().next() == Some("lo"),
            "offline namespace has an IPv4 route outside loopback",
        )?;
    }
    for line in ipv6.lines() {
        need(
            admission,
            line.split_ascii_whitespace().count() == 10
                && line.split_ascii_whitespace().last() == Some("lo"),
            "offline namespace has an IPv6 route outside loopback",
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    #[test]
    fn probe_arguments_share_the_callers_allowance() {
        let args = ["workspace-probe", "fresh", "/own", "/other", "/secret"];
        td_alloc::with_reservation_limit(0, || {
            for attempts in 0..=args.len() {
                assert_eq!(
                    words(&td_alloc::Alloc::new(attempts), &args),
                    Err(String::new())
                );
            }
            assert_eq!(
                words(&td_alloc::Alloc::new(args.len() + 1), &args).unwrap(),
                args
            );
            let none = td_alloc::Alloc::new(0);
            assert!(words(&none, &[]).unwrap().is_empty());
            assert_eq!(inside(&none, &[]), Err(String::new()));
        });
    }

    #[test]
    fn bounded_probe_replies_and_proc_input() {
        let none = td_alloc::Alloc::new(0);
        let mut output = [b' '; 1024];
        assert_eq!(append_output(&none, &mut output, 1023, b"7").unwrap(), 1024);
        assert_eq!(output_uid(&none, &output).unwrap(), 7);
        assert_eq!(
            append_output(&none, &mut output, 1024, b"x"),
            Err(String::new())
        );
        let mut reply = [b' '; 32];
        reply[0] = b'9';
        assert_eq!(read_review_uid(&none, &reply[..31]).unwrap(), 9);
        assert!(read_review_uid(&none, &reply[..]).is_err());
        let dir = td_fs::TempDir::new("oracle-proc-read").unwrap();
        let path = dir.path().join("input");
        let path = path.to_str().unwrap();
        fs::write(path, b"route").unwrap();
        td_alloc::with_reservation_limit(0, || {
            assert_eq!(proc_text(&none, path), Err(String::new()));
            assert_eq!(proc_text(&td_alloc::Alloc::new(1), path).unwrap(), "route");
            assert_eq!(proc_text(&UNLIMITED, path).unwrap(), "route");
        });
        fs::File::create(path)
            .unwrap()
            .set_len(1024 * 1024 + 1)
            .unwrap();
        assert!(proc_text(&UNLIMITED, path).unwrap_err().contains("exceeds"));
        let a = td_alloc::Alloc::new(1);
        assert_eq!(io_error(&a, std::io::ErrorKind::OutOfMemory.into()), "");
        assert_eq!(string(&a, "still admitted").unwrap(), "still admitted");
    }

    const DEV: &str = "header\nheader\n lo: 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n";
    const SIT: &str = " sit0: 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n";
    #[test]
    fn inert_tunnel_is_offline_but_not_evidence_of_host_networking() {
        network_devices(&UNLIMITED, DEV, true).unwrap();
        network_devices(&UNLIMITED, &format!("{DEV}{SIT}"), true).unwrap();
        assert!(network_devices(&UNLIMITED, &format!("{DEV}{SIT}"), false).is_err());
        assert!(network_devices(
            &UNLIMITED,
            &format!("{DEV}{}", SIT.replace("0 0 0 0 0", "1 0 0 0 0")),
            true
        )
        .is_err());
        let host = format!("{DEV}{SIT} eth0: 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n");
        assert!(network_devices(&UNLIMITED, &host, true).is_err());
        network_devices(&UNLIMITED, &host, false).unwrap();
        assert!(network_devices(&UNLIMITED, "", true).is_err());
        offline_routes(&UNLIMITED, "Iface\n", "").unwrap();
        offline_routes(
            &UNLIMITED,
            "Iface\nlo 0 0 0 0 0 0 0 0 0 0\n",
            "0 0 0 0 0 0 0 0 0 lo\n",
        )
        .unwrap();
        assert!(offline_routes(&UNLIMITED, "Iface\neth0 0 0 0 0 0 0 0 0 0 0\n", "").is_err());
        assert!(offline_routes(&UNLIMITED, "Iface\n", "0 0 0 0 0 0 0 0 0 sit0\n").is_err());
        assert!(offline_routes(&UNLIMITED, "Iface\n", "0 0 0 0 0 0 0 0 0 eth0\n").is_err());
    }
}
