//! Forced Git command. The SSH server supplies a fixed project and agent.
use super::*;
use integrate::own::machines::Kind;
use std::ffi::OsStr;
use td_db_client::wire::Ready;

use integrate::MAIN;
pub(super) mod mail;
pub(super) mod pace;
pub(super) mod task;

/// Main's tip as a branch's new starting point.
#[derive(Clone, Copy)]
pub(super) struct Seed {
    pub id: Id,
    series: u64,
    root: [u8; 32],
    // The generation whose main state this is.
    at: u64,
}

impl Seed {
    /// Main as generation `at` left it.
    pub(super) fn of(main: &Head, at: u64) -> Self {
        Self {
            id: main.id,
            series: main.series,
            root: main.digest,
            at,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Submission<'a> {
    actor: &'a str,
    version: u64,
    grant: &'a str,
    pub seed: Option<Seed>,
}

impl<'a> Submission<'a> {
    /// The caller checked that the grant covers the branch it writes.
    pub(super) fn new(actor: &'a str, version: u64, grant: &'a str, seed: Option<Seed>) -> Self {
        Self {
            actor,
            version,
            grant,
            seed,
        }
    }

    pub(super) fn commit(
        self,
        db: &mut Db<'_>,
        generation: u64,
        edit: &Edit<'_>,
        advance: CallIn<'_>,
        write: CallIn<'_>,
    ) -> Result<bool, Failure> {
        let epoch = db.ready.store_epoch;
        if !receive::covers(self.grant, edit.name) {
            return Err(Failure::AccessDenied);
        }
        let auth = CallIn {
            statement: db.statement("authorize_push")?,
            args: &[
                Arg::Value(Uint(generation)),
                Arg::Value(Text(self.actor)),
                Arg::Value(Uint(self.version)),
                Arg::Value(Text(self.grant)),
                Arg::Value(Bytes(&epoch)),
            ],
        };
        let renew = CallIn {
            statement: db.statement("renew_claims")?,
            args: &[Arg::Value(Text(edit.name)), issues::stale(db)?],
        };
        let Some(seed) = self.seed else {
            // Deleting a branch is no work on what it claims.
            return match edit.new {
                Some(_) => db.txn(&[advance, auth, write, renew]),
                None => db.txn(&[advance, auth, write]),
            };
        };
        // Seeding and submitting have separate log entries but only one commit.
        let mut prev = [0; 64];
        let mut id = [0; 64];
        let old = match edit.old {
            Some(old) => format_into(&mut prev, format_args!("{old}")).map_err(|_| invalid())?,
            None => "-",
        };
        let tip = format_into(&mut id, format_args!("{}", seed.id)).map_err(|_| invalid())?;
        let base = generation.checked_sub(1).ok_or_else(invalid)?;
        // A checkpoint immediately supersedes the seed and needs no private series.
        let inherit = if edit.new.is_some_and(|(_, pack)| pack.extension.is_some()) {
            seed.series
        } else {
            0
        };
        let start = CallIn {
            statement: db.statement("seed_branch")?,
            args: &[
                Arg::Value(Uint(base)),
                Arg::Value(Text(edit.name)),
                Arg::Value(Text(old)),
                Arg::Value(Text(tip)),
                Arg::Value(Uint(seed.at)),
                Arg::Value(Uint(seed.series)),
                Arg::Value(Bytes(&seed.root)),
                Arg::Value(Uint(inherit)),
            ],
        };
        let next = CallIn {
            statement: advance.statement,
            args: &[Arg::Value(Uint(base))],
        };
        db.txn(&[advance, auth, start, next, write, renew])
    }
}

fn configure(
    path: &Path,
    actor: &str,
    previous: u64,
    grant: &str,
    access: &str,
) -> Result<(), Failure> {
    integrate::check_name(actor)?;
    if !receive::valid_grant(grant)
        || !matches!(access, "off" | "write" | "trusted-sha1")
        || previous == u64::MAX
        || (previous == 0 && access == "off")
    {
        return Err(Failure::Usage);
    }
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let lock = directory(path)?;
        lock.lock()?;
        let generation = db.snapshot(|db| {
            let (format, generation) = current(db)?;
            if !matches!(
                (format, access),
                (_, "off") | (Format::Sha1, "trusted-sha1") | (Format::Sha256, "write")
            ) {
                return Err(Failure::Usage);
            }
            if previous == 0 {
                let mut n = 0;
                db.query("agents", &[], |_| {
                    n += 1;
                    Ok(())
                })?;
                if n >= refs::MAX_BRANCHES {
                    return Err(refs::Error::Limit.into());
                }
            }
            Ok(generation)
        })?;
        let epoch = db.ready.store_epoch;
        if !db.txn(&[CallIn {
            statement: db.statement("configure_agent")?,
            args: &[
                Arg::Value(Text(actor)),
                Arg::Value(Uint(previous)),
                Arg::Value(Text(grant)),
                Arg::Value(Text(access)),
                Arg::Value(Bytes(&epoch)),
                Arg::Value(Uint(generation)),
            ],
        }])? {
            return Err(refs::Error::Stale.into());
        }
        Ok(())
    })
}

fn list(path: &Path, after: Option<u64>, mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        db.snapshot(|db| {
            current(db)?;
            match after {
                None => db.query("agents", &[], |row| {
                    let mode = if bytes::<16>(&row, 4)? == epoch {
                        text(&row, 3)?
                    } else {
                        "restored"
                    };
                    writeln!(
                        out,
                        "{} {}.{:032x} {} {mode}",
                        text(&row, 0)?,
                        number(&row, 1)?,
                        u128::from_be_bytes(bytes::<16>(&row, 4)?),
                        text(&row, 2)?
                    )?;
                    Ok(())
                }),
                Some(n) => db.query("agent_pushes", &[Arg::Value(Uint(n))], |row| {
                    writeln!(
                        out,
                        "{} {} {}",
                        number(&row, 0)?,
                        text(&row, 1)?,
                        number(&row, 2)?
                    )?;
                    Ok(())
                }),
            }
        })
    })?;
    Ok(out.flush()?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Fetch,
    Push,
}

fn parse(project: &str, command: &str) -> Result<Request, Failure> {
    integrate::check_name(project)?;
    let (verb, argument) = command.split_once(" '").ok_or(Failure::Usage)?;
    let path = argument.strip_suffix('\'').ok_or(Failure::Usage)?;
    let path = path.strip_prefix('/').unwrap_or(path);
    if path != project {
        return Err(Failure::Usage);
    }
    match verb {
        "git-upload-pack" => Ok(Request::Fetch),
        "git-receive-pack" => Ok(Request::Push),
        _ => Err(Failure::Usage),
    }
}

struct Session {
    ready: Ready,
    objects: Objects,
    format: Format,
    /// The agent's grant and its version; a reviewer has none.
    grant: Option<(String, u64)>,
    refs: Vec<Ref>,
    main_at: Option<u64>,
}

/// The agent's current grant and its version, read at admission. The
/// session keeps that version: each write transaction requires it still
/// current, so a later set-agent ends the session's writes, and the next
/// session reads the new grant. A grant set before a restore carries the
/// old epoch and admits nothing until set-agent reauthorizes it.
pub(super) fn authorized(
    db: &mut Db<'_>,
    admission: &impl Reservations,
    actor: &str,
    format: Format,
) -> Result<(String, u64), Failure> {
    let epoch = db.ready.store_epoch;
    let mut grant = None;
    db.query("agent", &[Arg::Value(Text(actor))], |row| {
        if let Some(topic) = granted(&row, 1, epoch, format)? {
            grant = Some((
                td_alloc::string_in(admission, topic).map_err(|_| refs::Error::Allocation)?,
                number(&row, 0)?,
            ));
        }
        Ok(())
    })?;
    grant.ok_or(Failure::AccessDenied)
}

/// The branches of a grant, if it is in force. Its topic, access and epoch
/// stand in `row` from column `at` on.
pub(super) fn granted<'a>(
    row: &'a td_db_client::wire::Row<'_>,
    at: usize,
    epoch: [u8; 16],
    format: Format,
) -> Result<Option<&'a str>, Failure> {
    let topic = text(row, at)?;
    let access = matches!(
        (format, text(row, at + 1)?),
        (Format::Sha1, "trusted-sha1") | (Format::Sha256, "write")
    );
    let whole = access && bytes::<16>(row, at + 2)? == epoch && receive::valid_grant(topic);
    Ok(whole.then_some(topic))
}

// Main, then every submittable branch, as one snapshot saw them. Every
// agent and reviewer reads every branch; the grant limits only what an
// agent writes.
fn admit(
    admission: &impl Reservations,
    path: &Path,
    agent: Option<&str>,
) -> Result<Session, Failure> {
    if let Some(actor) = agent {
        integrate::check_name(actor)?;
    }
    connect(|db| {
        let ready = db.ready;
        let objects = Objects::open(path, &ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let grant = match agent {
                Some(actor) => Some(authorized(db, admission, actor, format)?),
                None => None,
            };
            let mut names: Vec<String> = Vec::new();
            db.query("heads", &[], |row| {
                let name = text(&row, 0)?;
                if submittable(name) {
                    let name = td_alloc::string_in(admission, name)
                        .map_err(|_| refs::Error::Allocation)?;
                    td_alloc::push_in(admission, &mut names, name)
                        .map_err(|_| refs::Error::Allocation)?;
                }
                Ok(())
            })?;
            let mut refs = td_alloc::with_capacity_in(admission, names.len() + 1)
                .map_err(|_| refs::Error::Allocation)?;
            let main = branch(admission, db, format, MAIN)?.ok_or(Failure::MissingBranch)?;
            let main_at = receive::main_tip(db, main.id)?;
            let name = td_alloc::string_in(admission, MAIN).map_err(|_| refs::Error::Allocation)?;
            td_alloc::push_in(admission, &mut refs, Ref { name, head: main })
                .map_err(|_| refs::Error::Allocation)?;
            for name in names {
                let head = branch(admission, db, format, &name)?.ok_or_else(invalid)?;
                td_alloc::push_in(admission, &mut refs, Ref { name, head })
                    .map_err(|_| refs::Error::Allocation)?;
            }
            Ok(Session {
                ready,
                objects,
                format,
                grant,
                refs,
                main_at,
            })
        })
    })
}

fn parse_grant(grant: &str) -> Result<(u64, [u8; 16]), Failure> {
    let (version, epoch) = grant.split_once('.').ok_or(Failure::Usage)?;
    let version = revision_number(version)?;
    if epoch.len() != 32
        || !epoch
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(Failure::Usage);
    }
    let epoch = u128::from_str_radix(epoch, 16).map_err(|_| Failure::Usage)?;

    Ok((version, epoch.to_be_bytes()))
}

enum TaskRead {
    Assignment,
    Feedback(Option<u64>),
    Resume(u64, [u8; 32]),
}

fn task_request(original: &str, project: &str) -> Result<Option<TaskRead>, Failure> {
    let mut parts = original.split(' ');
    let Some(verb @ ("task" | "feedback" | "resume")) = parts.next() else {
        return Ok(None);
    };
    if parts.next() != Some(project) {
        return Err(Failure::Usage);
    }
    let request = match verb {
        "task" => TaskRead::Assignment,
        "feedback" => TaskRead::Feedback(parts.next().map(revision_number).transpose()?),
        "resume" => TaskRead::Resume(
            revision_number(parts.next().ok_or(Failure::Usage)?)?,
            checks::digest(parts.next().ok_or(Failure::Usage)?)?,
        ),
        _ => return Err(Failure::Usage),
    };
    if parts.next().is_some() {
        return Err(Failure::Usage);
    }
    Ok(Some(request))
}

/// The command a key's session asks for, watched from here on: one process
/// handles one exchange, as long as that moves.
fn asked() -> Result<String, Failure> {
    let original = std::env::var("SSH_ORIGINAL_COMMAND").map_err(|_| Failure::Usage)?;
    pace::watch()?;
    Ok(original)
}

/// Say who may, to a key that asks for what only the owner does.
fn owners(original: &str) -> Result<(), Failure> {
    use integrate::opinion::accept;
    let op = original.split(' ').next().unwrap_or_default();
    if accept::COMMANDS.contains(&op) {
        return Err(accept::OWNER_ONLY);
    }
    Ok(())
}

/// A reviewer's session: a Git read of main and every branch, the next
/// review asked for, the commits it is of, or one review. It holds no
/// grant and writes nothing else.
fn serve_reviewer(
    admission: &(impl Reservations + Sync),
    path: &Path,
    project: &str,
    reviewer: &str,
    out: impl Write,
) -> Result<(), Failure> {
    let original = asked()?;
    integrate::check_name(project)?;
    integrate::check_name(reviewer)?;
    let mut words = original.split(' ');
    if let Some(to) = original.strip_prefix(REPORT) {
        return report(admission, path, Kind::Reviewer, (project, reviewer), to);
    }
    owners(&original)?;
    if let Some(op @ ("review" | "review-next" | "review-stands" | "review-bundle")) = words.next()
    {
        if words.next() != Some(project) {
            return Err(Failure::Usage);
        }
        if op == "review-next" {
            return integrate::opinion::wanted::next(admission, path, reviewer, words, out);
        }
        if op == "review-stands" {
            return integrate::opinion::wanted::stands(path, words, out);
        }
        if op == "review-bundle" {
            return integrate::opinion::wanted::bundle(admission, path, words, out);
        }
        let input = pace::input();
        return integrate::opinion::post(admission, path, reviewer, words, input, out);
    }
    if parse(project, &original)? != Request::Fetch {
        return Err(Failure::AccessDenied);
    }
    let s = admit(admission, path, None)?;
    let input = pace::input();
    s.objects
        .upload_refs(admission, s.format, &s.refs, input, out)
}

/// By this a machine reports itself, with its text on the input. The project
/// follows.
const REPORT: &str = "machine-report ";

fn report(
    admission: &impl Reservations,
    path: &Path,
    kind: Kind,
    (project, name): (&str, &str),
    to: &str,
) -> Result<(), Failure> {
    if to != project {
        return Err(Failure::Usage);
    }
    integrate::own::machines::take(admission, path, kind, name, pace::input())
}

fn serve(
    admission: &(impl Reservations + Sync),
    path: &Path,
    project: &str,
    actor: &str,
    mut out: impl Write,
) -> Result<(), Failure> {
    let original = asked()?;
    let mut words = original.split(' ');
    if let Some(to) = original.strip_prefix(REPORT) {
        integrate::check_name(project)?;
        return report(admission, path, Kind::Agent, (project, actor), to);
    }
    owners(&original)?;
    let checking = integrate::own::AGENT;
    if let Some(op) = words
        .next()
        .filter(|op| issues::AGENT.contains(op) || checking.contains(op))
    {
        integrate::check_name(project)?;
        if words.next() != Some(project) {
            return Err(Failure::Usage);
        }
        if checking.contains(&op) {
            return integrate::own::agent(admission, path, actor, op, words, out);
        }
        return issues::agent(admission, path, actor, op, words, out);
    }
    if let Some(request) = task_request(&original, project)? {
        integrate::check_name(actor)?;
        integrate::check_name(project)?;
        // A slow reader must not pin a database snapshot.
        let mut reply = td_alloc::filled_vec(
            admission,
            match request {
                TaskRead::Assignment => 2 << 10,
                TaskRead::Feedback(_) | TaskRead::Resume(..) => 96 << 10,
            },
            0u8,
        )
        .map_err(|_| refs::Error::Allocation)?;
        let mut dst = reply.as_mut_slice();
        connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            db.snapshot(|db| {
                let (format, _) = current(db)?;
                let (_, version) = authorized(db, admission, actor, format)?;
                if !matches!(request, TaskRead::Feedback(_)) {
                    task::read(db, actor, version, &mut dst, Failure::AccessDenied)?;
                }
                match request {
                    TaskRead::Assignment => Ok(()),
                    TaskRead::Feedback(n) => mail::read(db, actor, version, n, None, &mut dst),
                    TaskRead::Resume(n, ticket) => {
                        mail::read(db, actor, version, Some(n), Some(ticket), &mut dst)
                    }
                }
            })
        })?;
        let left = dst.len();
        out.write_all(reply.get(..reply.len() - left).ok_or_else(invalid)?)?;
        return Ok(out.flush()?);
    }
    let request = parse(project, &original)?;
    let Session {
        ready,
        objects,
        format,
        grant,
        refs,
        main_at,
    } = admit(admission, path, Some(actor))?;
    let (grant, version) = grant.ok_or(Failure::AccessDenied)?;
    let input = pace::input();
    match request {
        Request::Fetch => objects.upload_refs(admission, format, &refs, input, out),
        Request::Push => receive::AgentPush {
            ready,
            objects,
            format,
            refs,
            project,
            grant: &grant,
            actor,
            version,
            main_at,
        }
        .serve(admission, input, out),
    }
}

fn arg(s: &OsStr) -> Result<&str, Failure> {
    s.to_str().ok_or(Failure::Usage)
}

pub(crate) fn run(
    admission: &(impl Reservations + Sync),
    op: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    out: impl Write,
) -> Result<(), Failure> {
    if matches!(op, "assign-task" | "task") {
        return task::run(op, path, args, out);
    }
    match (
        op,
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
    ) {
        ("agents", None, None, None, None, None) => list(path, None, out),
        ("agent-pushes", after, None, None, None, None) => list(
            path,
            Some(previous_number(arg(after
                .as_deref()
                .unwrap_or(OsStr::new("0")))?)?),
            out,
        ),
        ("set-agent", Some(name), Some(prev), Some(grant), Some(mode), None) => configure(
            path,
            arg(&name)?,
            previous_number(arg(&prev)?)?,
            arg(&grant)?,
            arg(&mode)?,
        ),
        ("ssh", Some(project), Some(name), None, None, None) => serve(
            admission,
            path,
            arg(&project)?,
            arg(&name)?,
            pace::output(out),
        ),
        ("ssh-reviewer", Some(project), Some(name), None, None, None) => serve_reviewer(
            admission,
            path,
            arg(&project)?,
            arg(&name)?,
            pace::output(out),
        ),
        _ => Err(Failure::Usage),
    }
}
