//! Each mirror consumes the same immutable landing log independently.
use super::*;
mod send;

fn transport(
    args: impl Iterator<Item = OsString>,
    mut save: impl FnMut(OsString) -> Result<(), Failure>,
) -> Result<[u8; 32], Failure> {
    let mut digest = Sha256::new();
    digest.update(b"td-forge receive-pack argv v1\0");
    program_args(args, |arg| {
        digest.update(&(arg.len() as u32).to_be_bytes());
        digest.update(arg.as_encoded_bytes());
        save(arg)
    })?;
    Ok(digest.finalize())
}

pub(super) struct Landing {
    pub(super) generation: u64,
    pub(super) ticket: [u8; 32],
    pub(super) result: Id,
}

pub(super) struct Mirror {
    binding: [u8; 32],
    restore: Option<[u8; 32]>,
    pub(super) confirmed: u64,
    pub(super) attempt: u64,
    pending: &'static str,
    pub(super) expected: Option<Id>,
    pub(super) next: Option<Landing>,
}

impl Mirror {
    fn read(db: &mut Db<'_>, format: Format, name: &str) -> Result<Self, Failure> {
        let parse = |s: &str| Id::from_hex(format, s).ok_or_else(invalid);
        let mut entry = None;
        let epoch = db.ready.store_epoch;
        let store = db.ready.store_id;
        db.query("mirror", &[Arg::Value(Text(name))], |r| {
            let expected = match text(&r, 4)? {
                "-" => None,
                id => Some(parse(id)?),
            };
            let binding = bytes::<32>(&r, 0)?;
            let restore = (bytes::<16>(&r, 1)? != epoch).then(|| {
                let mut hash = Sha256::new();
                hash.update(b"td-forge mirror restore v1\0");
                hash.update(&store);
                hash.update(&epoch);
                hash.update(&binding);
                hash.update(name.as_bytes());
                hash.finalize()
            });
            entry = Some((
                number(&r, 2)?,
                Self {
                    binding,
                    restore,
                    confirmed: number(&r, 3)?,
                    attempt: number(&r, 5)?,
                    pending: "pending",
                    expected,
                    next: None,
                },
            ));
            Ok(())
        })?;
        let (first, mut mirror) = entry.ok_or(Failure::MissingMirror)?;
        if mirror.confirmed > 0 && (mirror.expected.is_none() || mirror.attempt == 0) {
            return Err(invalid().into());
        }
        if mirror.attempt > 0 {
            let mut state = None;
            db.query(
                "delivery",
                &[Arg::Value(Text(name)), Arg::Value(Uint(mirror.attempt))],
                |r| {
                    state = Some(match text(&r, 0)? {
                        "sent" | "observed" => "pending",
                        "diverged" => "diverged",
                        "sending" => "sending",
                        "retry" | "uncertain" => "retry",
                        _ => return Err(invalid().into()),
                    });
                    Ok(())
                },
            )?;
            mirror.pending = state.ok_or_else(invalid)?;
        }
        let after = mirror
            .confirmed
            .max(first.checked_sub(1).ok_or_else(invalid)?);
        db.query("next_landing", &[Arg::Value(Uint(after))], |r| {
            let generation = number(&r, 0)?;
            let against = parse(text(&r, 2)?)?;
            if (mirror.confirmed == 0 && generation != first)
                || (mirror.expected != Some(against)
                    && (mirror.confirmed != 0 || mirror.expected.is_some()))
            {
                return Err(invalid().into());
            }
            mirror.next = Some(Landing {
                generation,
                ticket: bytes(&r, 1)?,
                result: parse(text(&r, 3)?)?,
            });
            Ok(())
        })?;
        if mirror.next.is_none() && (mirror.confirmed == 0 || mirror.pending != "pending") {
            return Err(invalid().into());
        }
        Ok(mirror)
    }

    pub(super) fn state(&self) -> &'static str {
        if self.restore.is_some() {
            "restore"
        } else if self.next.is_some() {
            self.pending
        } else {
            "current"
        }
    }

    fn show(&self, name: &str, mut out: impl Write) -> Result<(), Failure> {
        let state = self.state();
        write!(out, "{name} {state} {} ", self.confirmed)?;
        if let Some(id) = self.expected {
            write!(out, "{id} ")?;
        } else {
            write!(out, "- ")?;
        }
        if let Some(next) = &self.next {
            write!(
                out,
                "{} {} {} ",
                next.generation,
                Id::Sha256(next.ticket),
                next.result
            )?;
        } else {
            write!(out, "0 - - ")?;
        }
        write!(out, "{} {}", self.attempt, Id::Sha256(self.binding))?;
        if let Some(token) = self.restore {
            write!(out, " {}", Id::Sha256(token))?;
        }
        Ok(writeln!(out)?)
    }
}

pub(in crate::repository) fn check_name(name: &str) -> Result<(), Failure> {
    if name.len() > 64
        || !name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(Failure::Usage);
    }
    Ok(())
}

fn list(
    admission: &impl Reservations,
    path: &Path,
    after: &str,
    mut out: impl Write,
) -> Result<(), Failure> {
    for (name, mirror) in page(admission, path, after, false)? {
        mirror.show(&name, &mut out)?;
    }
    Ok(out.flush()?)
}

pub(super) fn page(
    admission: &impl Reservations,
    path: &Path,
    after: &str,
    require_protection: bool,
) -> Result<Vec<(String, Mirror)>, Failure> {
    if !after.is_empty() {
        check_name(after)?;
    }
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            if require_protection && !protected(db)? {
                return Err(invalid().into());
            }
            let mut names = Vec::new();
            db.query("mirror_names", &[Arg::Value(Text(after))], |r| {
                let name = text(&r, 0)?;
                check_name(name).map_err(|_| invalid())?;
                let name =
                    td_alloc::string_in(admission, name).map_err(|_| refs::Error::Allocation)?;
                td_alloc::push_in(admission, &mut names, name)
                    .map_err(|_| refs::Error::Allocation)?;
                Ok(())
            })?;
            let mut page = Vec::new();
            for name in names {
                let mirror = Mirror::read(db, format, &name)?;
                td_alloc::push_in(admission, &mut page, (name, mirror))
                    .map_err(|_| refs::Error::Allocation)?;
            }
            Ok(page)
        })
    })
}

pub(super) fn run(
    admission: &(impl Reservations + Sync),
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let raw = args.next();
    let name = raw.as_deref().map(arg).transpose()?;
    if let Some(name) = name {
        check_name(name)?;
    }
    if command == "mirrors" {
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        return list(admission, path, name.unwrap_or(""), out);
    }
    let name = name.ok_or(Failure::Usage)?;
    if command == "mirror-log" {
        let after = match (args.next(), args.next()) {
            (None, None) => 0,
            (Some(n), None) => previous_number(arg(&n)?)?,
            _ => return Err(Failure::Usage),
        };
        return history(path, name, after, out);
    }
    if command == "mirror-status" {
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        let mirror = connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            db.snapshot(|db| {
                let (format, _) = current(db)?;
                Mirror::read(db, format, name)
            })
        })?;
        mirror.show(name, &mut out)?;
        return Ok(out.flush()?);
    }
    let bound = |args| {
        let mut argv = Vec::new();
        let binding = transport(args, |arg| {
            td_alloc::push_in(admission, &mut argv, arg).map_err(|_| refs::Error::Allocation.into())
        })?;
        Ok::<_, Failure>((argv, binding))
    };
    if matches!(command, "publish-queue" | "publish-live") {
        let delay = if command == "publish-live" {
            Some(args.next().ok_or(Failure::Usage)?)
        } else {
            None
        };
        let (argv, binding) = bound(args)?;
        let peer = send::Peer {
            path,
            name,
            argv: &argv,
            binding: &binding,
        };
        return match delay {
            Some(raw) => schedule::repeat(command, arg(&raw)?, || peer.batch(admission, None)),
            None => peer.batch(admission, None),
        };
    }
    if command == "resume-mirror" {
        let raw = args.next().ok_or(Failure::Usage)?;
        let token = checks::digest(arg(&raw)?)?;
        let (argv, binding) = bound(args)?;
        return send::resume(admission, path, name, &token, &argv, &binding);
    }
    let (Some(ticket), Some(id)) = (args.next(), args.next()) else {
        return Err(Failure::Usage);
    };
    let ticket = checks::digest(arg(&ticket)?)?;
    let result = arg(&id)?;
    let algorithm = [Format::Sha1, Format::Sha256]
        .into_iter()
        .find(|f| Id::from_hex(*f, result).is_some())
        .ok_or(Failure::Usage)?;
    if matches!(command, "publish" | "publish-through") {
        let raw = args.next().ok_or(Failure::Usage)?;
        let prior = previous_number(arg(&raw)?)?;
        let (argv, binding) = bound(args)?;
        let peer = send::Peer {
            path,
            name,
            argv: &argv,
            binding: &binding,
        };
        if command == "publish-through" {
            return peer.batch(admission, Some((&ticket, result, prior)));
        }
        return peer.publish(admission, &ticket, result, prior, None);
    }
    let old = args.next().ok_or(Failure::Usage)?;
    let expected = arg(&old)?;
    if expected != "-" && Id::from_hex(algorithm, expected).is_none() {
        return Err(Failure::Usage);
    }
    let binding = transport(args, |_| Ok(()))?;
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let (format, _) = current(db)?;
        if algorithm != format {
            return Err(Failure::Usage);
        }
        let epoch = db.ready.store_epoch;
        apply(
            db,
            "add_mirror",
            &[
                Arg::Value(Text(name)),
                Arg::Value(Bytes(&binding)),
                Arg::Value(Bytes(&epoch)),
                Arg::Value(Bytes(&ticket)),
                Arg::Value(Text(result)),
                Arg::Value(Text(expected)),
            ],
        )
    })
}

fn history(path: &Path, name: &str, mut after: u64, mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let end = Mirror::read(db, format, name)?.attempt;
            while after < end {
                let previous = after;
                db.query(
                    "delivery_log",
                    &[Arg::Value(Text(name)), Arg::Value(Uint(after))],
                    |r| {
                        after = number(&r, 0)?;
                        writeln!(
                            out,
                            "{after} {} {} {} {}",
                            number(&r, 1)?,
                            Id::Sha256(bytes(&r, 2)?),
                            text(&r, 3)?,
                            text(&r, 4)?
                        )?;
                        Ok(())
                    },
                )?;
                if after <= previous {
                    return Err(invalid().into());
                }
            }
            Ok(())
        })
    })?;
    Ok(out.flush()?)
}
