//! Each mirror consumes the same immutable landing log independently.
use super::*;
mod send;

fn transport(
    mut args: impl Iterator<Item = OsString>,
    mut save: impl FnMut(OsString) -> Result<(), Failure>,
) -> Result<[u8; 32], Failure> {
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--")) {
        return Err(Failure::Usage);
    }
    let mut digest = Sha256::new();
    digest.update(b"td-forge receive-pack argv v1\0");
    let mut count = 0;
    for arg in args {
        if count >= 32 || arg.len() > 1024 || (count == 0 && !Path::new(&arg).is_absolute()) {
            return Err(Failure::Usage);
        }
        digest.update(&(arg.len() as u32).to_be_bytes());
        digest.update(arg.as_encoded_bytes());
        save(arg)?;
        count += 1;
    }
    if count == 0 {
        return Err(Failure::Usage);
    }
    Ok(digest.finalize())
}

struct Landing {
    generation: u64,
    ticket: [u8; 32],
    result: Id,
}

struct Mirror {
    binding: [u8; 32],
    restored: bool,
    confirmed: u64,
    expected: Option<Id>,
    next: Option<Landing>,
}

impl Mirror {
    fn read(db: &mut Db<'_>, format: Format, name: &str) -> Result<Self, Failure> {
        let parse = |s: &str| Id::from_hex(format, s).ok_or_else(invalid);
        let mut entry = None;
        let epoch = db.ready.store_epoch;
        db.query("mirror", &[Arg::Value(Text(name))], |r| {
            let expected = match text(&r, 4)? {
                "-" => None,
                id => Some(parse(id)?),
            };
            entry = Some((
                number(&r, 2)?,
                Self {
                    binding: bytes(&r, 0)?,
                    restored: bytes::<16>(&r, 1)? != epoch,
                    confirmed: number(&r, 3)?,
                    expected,
                    next: None,
                },
            ));
            Ok(())
        })?;
        let (first, mut mirror) = entry.ok_or(Failure::MissingMirror)?;
        if mirror.confirmed > 0 && mirror.expected.is_none() {
            return Err(invalid().into());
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
        if mirror.next.is_none() && mirror.confirmed == 0 {
            return Err(invalid().into());
        }
        Ok(mirror)
    }

    fn show(&self, name: &str, mut out: impl Write) -> Result<(), Failure> {
        let state = if self.restored {
            "restore"
        } else if self.next.is_some() {
            "pending"
        } else {
            "current"
        };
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
        writeln!(out, "{}", Id::Sha256(self.binding))?;
        Ok(out.flush()?)
    }
}

pub(super) fn run(
    admission: &(impl Reservations + Sync),
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    out: impl Write,
) -> Result<(), Failure> {
    let raw = args.next().ok_or(Failure::Usage)?;
    let name = arg(&raw)?;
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
        return mirror.show(name, out);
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
    if command == "publish" {
        let mut argv = Vec::new();
        let binding = transport(args, |arg| {
            td_alloc::push_in(admission, &mut argv, arg).map_err(|_| refs::Error::Allocation.into())
        })?;
        return send::publish(admission, path, name, &ticket, result, &argv, &binding);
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
