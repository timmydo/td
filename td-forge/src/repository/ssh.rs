//! Forced Git command. The SSH server supplies a fixed project and grant.
use super::*;
use std::ffi::OsStr;
use td_db_client::wire::Ready;

use integrate::MAIN;
pub(super) mod mail;
pub(super) mod task;

#[derive(Clone, Copy)]
pub(super) struct Seed {
    pub id: Id,
    series: u64,
    root: [u8; 32],
}

#[derive(Clone, Copy)]
pub(super) struct Submission<'a> {
    actor: &'a str,
    version: u64,
    pub seed: Option<Seed>,
}

impl Submission<'_> {
    pub(super) fn commit(
        self,
        db: &mut Db<'_>,
        generation: u64,
        edit: &Edit<'_>,
        advance: CallIn<'_>,
        write: CallIn<'_>,
    ) -> Result<bool, Failure> {
        let epoch = db.ready.store_epoch;
        let auth = CallIn {
            statement: db.statement("authorize_push")?,
            args: &[
                Arg::Value(Uint(generation)),
                Arg::Value(Text(self.actor)),
                Arg::Value(Uint(self.version)),
                Arg::Value(Text(edit.name)),
                Arg::Value(Bytes(&epoch)),
            ],
        };
        let Some(seed) = self.seed else {
            return db.txn(&[advance, auth, write]);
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
            statement: db.statement("seed_topic")?,
            args: &[
                Arg::Value(Uint(base)),
                Arg::Value(Text(edit.name)),
                Arg::Value(Text(old)),
                Arg::Value(Text(tip)),
                Arg::Value(Uint(seed.series)),
                Arg::Value(Bytes(&seed.root)),
                Arg::Value(Uint(inherit)),
            ],
        };
        let next = CallIn {
            statement: advance.statement,
            args: &[Arg::Value(Uint(base))],
        };
        db.txn(&[advance, auth, start, next, write])
    }
}

fn configure(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    previous: u64,
    topic: &str,
    access: &str,
) -> Result<(), Failure> {
    integrate::check_name(actor)?;
    if !valid_topic(topic)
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
                heads(db, admission, format)?.preflight(&[Change {
                    name: topic,
                    old: None,
                    new: Some(()),
                }])?;
                let mut n = 0;
                db.query("agents", &[], |row| {
                    n += 1;
                    let other = text(&row, 2)?;
                    if other == topic || refs::conflicts(other, topic) {
                        return Err(refs::Error::Conflict.into());
                    }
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
                Arg::Value(Text(topic)),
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

enum Request<'a> {
    Main,
    Topic,
    Push(Option<&'a str>),
}

fn parse<'a>(project: &str, command: &'a str) -> Result<Request<'a>, Failure> {
    integrate::check_name(project)?;
    let (verb, argument) = command.split_once(" '").ok_or(Failure::Usage)?;
    let path = argument.strip_suffix('\'').ok_or(Failure::Usage)?;
    let path = path.strip_prefix('/').unwrap_or(path);
    let suffix = path.strip_prefix(project).ok_or(Failure::Usage)?;
    match (verb, suffix) {
        ("git-upload-pack", "") => Ok(Request::Main),
        ("git-upload-pack", "/topic") => Ok(Request::Topic),
        ("git-receive-pack", "") => Ok(Request::Push(None)),
        ("git-receive-pack", path) => {
            let old = path
                .strip_prefix("/onto/")
                .filter(|s| {
                    matches!(s.len(), 40 | 64)
                        && s.bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                })
                .ok_or(Failure::Usage)?;
            Ok(Request::Push(Some(old)))
        }
        _ => Err(Failure::Usage),
    }
}

struct Session {
    ready: Ready,
    objects: Objects,
    format: Format,
    topic: String,
    head: Head,
    old: Option<Id>,
    seed: Option<Seed>,
}

fn authorized(
    db: &mut Db<'_>,
    admission: &impl Reservations,
    actor: &str,
    version: u64,
    format: Format,
) -> Result<String, Failure> {
    let epoch = db.ready.store_epoch;
    let mut grant = None;
    db.query("agent", &[Arg::Value(Text(actor))], |row| {
        if number(&row, 0)? == version
            && bytes::<16>(&row, 3)? == epoch
            && matches!(
                (format, text(&row, 2)?),
                (Format::Sha1, "trusted-sha1") | (Format::Sha256, "write")
            )
        {
            grant = Some(
                td_alloc::string_in(admission, text(&row, 1)?)
                    .map_err(|_| refs::Error::Allocation)?,
            );
        }
        Ok(())
    })?;
    grant
        .filter(|s| valid_topic(s))
        .ok_or(Failure::AccessDenied)
}

fn admit(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    version: u64,
    epoch: [u8; 16],
    request: &Request<'_>,
) -> Result<Session, Failure> {
    integrate::check_name(actor)?;
    connect(|db| {
        let ready = db.ready;
        if ready.store_epoch != epoch {
            return Err(Failure::AccessDenied);
        }
        let objects = Objects::open(path, &ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let topic = authorized(db, admission, actor, version, format)?;
            let mut head = if matches!(request, Request::Main) {
                None
            } else {
                branch(admission, db, format, &topic)?
            };
            let old = head.as_ref().map(|h| h.id);
            let mut seed = None;
            if let Request::Push(lease) = request {
                heads(db, admission, format)?.preflight(&[Change {
                    name: &topic,
                    old,
                    new: Some(()),
                }])?;
                if let Some(expected) = lease {
                    let id = Id::from_hex(format, expected).ok_or(Failure::Usage)?;
                    if old != Some(id) {
                        return Err(refs::Error::Stale.into());
                    }
                    head = None;
                }
            } else if matches!(request, Request::Topic) && old.is_none() {
                return Err(Failure::MissingBranch);
            }
            let head = match head {
                Some(h) => h,
                None => {
                    let main =
                        branch(admission, db, format, MAIN)?.ok_or(Failure::MissingBranch)?;
                    if matches!(request, Request::Push(_)) {
                        seed = Some(Seed {
                            id: main.id,
                            series: main.series,
                            root: main.digest,
                        });
                    }
                    main
                }
            };
            Ok(Session {
                ready,
                objects,
                format,
                topic,
                head,
                old,
                seed,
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

fn serve(
    admission: &(impl Reservations + Sync),
    path: &Path,
    project: &str,
    actor: &str,
    grant: &str,
    mut out: impl Write,
) -> Result<(), Failure> {
    let (version, epoch) = parse_grant(grant)?;
    let original = std::env::var("SSH_ORIGINAL_COMMAND").map_err(|_| Failure::Usage)?;

    // One process handles one exchange. No database snapshot survives discovery.
    std::thread::Builder::new().spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(600));
        std::process::exit(1)
    })?;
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
            if epoch != db.ready.store_epoch {
                return Err(Failure::AccessDenied);
            }
            Objects::open(path, &db.ready.store_id, false)?;
            db.snapshot(|db| {
                let (format, _) = current(db)?;
                authorized(db, admission, actor, version, format)?;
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
        topic,
        head,
        old,
        seed,
    } = admit(admission, path, actor, version, epoch, &request)?;
    let input = io::stdin().lock();
    match request {
        Request::Main | Request::Topic => {
            let name = if matches!(request, Request::Main) {
                MAIN
            } else {
                &topic
            };
            objects.upload(admission, name, format, &head, input, out)
        }
        Request::Push(_) => receive::Offer {
            ready,
            objects,
            format,
            name: &topic,
            base: Some(head),
            old,
            origin: Origin::Agent(Submission {
                actor,
                version,
                seed,
            }),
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
        ("set-agent", Some(name), Some(prev), Some(topic), Some(mode), None) => configure(
            admission,
            path,
            arg(&name)?,
            previous_number(arg(&prev)?)?,
            arg(&topic)?,
            arg(&mode)?,
        ),
        ("ssh", Some(project), Some(name), Some(version), None, None) => serve(
            admission,
            path,
            arg(&project)?,
            arg(&name)?,
            arg(&version)?,
            out,
        ),
        _ => Err(Failure::Usage),
    }
}
