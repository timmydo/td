//! One td-db store per repository, with immutable packs on local disk.
use super::{directory, invalid, Failure};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use td_alloc::{format_into, Reservations};
use td_db_client::wire::{Arg, CallIn, Row};
use td_db_types::Value::{self, Bytes, Text, Uint};
use td_git::pack::Id;
use td_git::refs::{self, Change, Table, MAX_CHANGES};
use td_git::Format;
use td_primitives::sha::{Digest, Sha256};

mod db;
mod objects;
mod receive;
use db::{connect, Db};
use objects::{Objects, Pack};
pub(super) use receive::receive;

fn text<'a>(row: &Row<'a>, i: usize) -> Result<&'a str, Failure> {
    match row.get(i) {
        Some(Text(t)) => Ok(t),
        _ => Err(invalid().into()),
    }
}

fn number(row: &Row<'_>, i: usize) -> Result<u64, Failure> {
    match row.get(i) {
        Some(Uint(n)) => Ok(n),
        _ => Err(invalid().into()),
    }
}

fn algorithm(name: &str) -> Result<Format, Failure> {
    match name {
        "sha1" => Ok(Format::Sha1),
        "sha256" => Ok(Format::Sha256),
        _ => Err(Failure::Usage),
    }
}

pub(super) fn init(path: &Path, format: &str) -> Result<(), Failure> {
    algorithm(format)?;
    connect(|db| {
        let mut existing = false;
        db.query("current", &[], |_| {
            existing = true;
            Ok(())
        })?;
        if existing {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        Objects::open(path, &db.ready.store_id, true)?;
        let init = db.statement("initialize")?;
        if !db.txn(&[CallIn {
            statement: init,
            args: &[Arg::Value(Text(format))],
        }])? {
            return Err(refs::Error::Stale.into());
        }
        Ok(())
    })
}

fn current(db: &mut Db<'_>) -> Result<(Format, u64), Failure> {
    let mut state = None;
    db.query("current", &[], |row| {
        state = Some((algorithm(text(&row, 0)?)?, number(&row, 1)?));
        Ok(())
    })?;
    state.ok_or_else(|| io::Error::other("uninitialized repository").into())
}

fn state(db: &mut Db<'_>, admission: &impl Reservations) -> Result<(Format, u64, Table), Failure> {
    let (format, generation) = current(db)?;
    let mut refs = Table::new(format);
    db.query("heads", &[], |r| {
        let id = Id::from_hex(format, text(&r, 1)?).ok_or_else(invalid)?;
        refs.load(admission, text(&r, 0)?, id)?;
        Ok(())
    })?;
    Ok((format, generation, refs))
}

#[derive(Clone, Copy)]
struct Head {
    id: Id,
    digest: [u8; 32],
}

fn branch(db: &mut Db<'_>, format: Format, name: &str) -> Result<Option<Head>, Failure> {
    let mut tip = None;
    db.query("branch", &[Arg::Value(Text(name))], |row| {
        let id = Id::from_hex(format, text(&row, 0)?).ok_or_else(invalid)?;
        let Some(Bytes(digest)) = row.get(1) else {
            return Err(invalid().into());
        };
        tip = Some(Head {
            id,
            digest: <[u8; 32]>::try_from(digest).map_err(|_| invalid())?,
        });
        Ok(())
    })?;
    Ok(tip)
}

type Edit<'a> = Change<'a, (Id, Pack)>;

fn commit(db: &mut Db<'_>, previous: u64, changes: &[Edit<'_>]) -> Result<bool, Failure> {
    let generation = previous.checked_add(1).ok_or_else(invalid)?;
    let guard = [Arg::Value(Uint(previous))];
    let first = CallIn {
        statement: db.statement("advance")?,
        args: &guard,
    };
    let mut calls = [first; MAX_CHANGES + 1];
    let mut args = [[Arg::Value(Value::Null); 7]; MAX_CHANGES];
    let mut ids = [[[0u8; 64]; 2]; MAX_CHANGES];
    let publish = db.statement("publish")?;
    let remove = db.statement("remove")?;
    for (pos, (((c, slot), fields), [old, new])) in changes
        .iter()
        .zip(calls.iter_mut().skip(1))
        .zip(&mut args)
        .zip(&mut ids)
        .enumerate()
    {
        let old = match c.old {
            Some(id) => format_into(old, format_args!("{id}")).map_err(|_| invalid())?,
            None => "-",
        };
        let [g, i, name, prev, tip, digest, size] = fields;
        *g = Arg::Value(Uint(generation));
        *i = Arg::Value(Uint(pos as u64));
        *name = Arg::Value(Text(c.name));
        *prev = Arg::Value(Text(old));
        *slot = if let Some((id, pack)) = &c.new {
            *tip = Arg::Value(Text(
                format_into(new, format_args!("{id}")).map_err(|_| invalid())?,
            ));
            *digest = Arg::Value(Bytes(&pack.digest));
            *size = Arg::Value(Uint(pack.size));
            CallIn {
                statement: publish,
                args: fields,
            }
        } else {
            CallIn {
                statement: remove,
                args: fields.get(..4).ok_or_else(invalid)?,
            }
        };
    }
    db.txn(calls.get(..=changes.len()).ok_or_else(invalid)?)
}

pub(super) fn update(
    admission: &impl Reservations,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
) -> Result<(), Failure> {
    let mut triples = [const { None }; MAX_CHANGES];
    let mut count = 0;
    while let Some(name) = args.next() {
        let slot = triples.get_mut(count).ok_or(refs::Error::Limit)?;
        *slot = Some((
            name,
            args.next().ok_or(Failure::Usage)?,
            args.next().ok_or(Failure::Usage)?,
        ));
        count += 1;
    }
    if count == 0 {
        return Err(Failure::Usage);
    }
    let mut plan = [Change {
        name: "",
        old: None,
        new: None,
    }; MAX_CHANGES];
    let plan = plan.get_mut(..count).ok_or(Failure::Usage)?;
    let (ready, objects, format) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        let (format, _, refs) = db.snapshot(|db| state(db, admission))?;
        for (change, (name, old, bundle)) in plan.iter_mut().zip(triples.iter().flatten()) {
            let old = old.to_str().ok_or(refs::Error::Invalid)?;
            *change = Change {
                name: name.to_str().ok_or(refs::Error::Invalid)?,
                old: if old == "-" {
                    None
                } else {
                    Some(Id::from_hex(format, old).ok_or(refs::Error::Invalid)?)
                },
                new: (bundle != "-").then_some(Path::new(bundle)),
            };
        }
        refs.preflight(plan)?;
        Ok((db.ready, objects, format))
    })?;

    // Hold neither a database snapshot nor a connection during verification.
    let mut batch = [Change {
        name: "",
        old: None,
        new: None,
    }; MAX_CHANGES];
    let edits = batch.get_mut(..count).ok_or(Failure::Usage)?;
    for (dest, c) in edits.iter_mut().zip(plan) {
        *dest = Change {
            name: c.name,
            old: c.old,
            new: c
                .new
                .map(|p| objects.install(admission, p, format, c.name))
                .transpose()?,
        };
    }
    publish(admission, ready, format, edits)
}

fn publish(
    admission: &impl Reservations,
    ready: td_db_client::wire::Ready,
    format: Format,
    edits: &[Edit<'_>],
) -> Result<(), Failure> {
    connect(|db| {
        if ready.store_id != db.ready.store_id || ready.store_epoch != db.ready.store_epoch {
            return Err(io::Error::other("database changed during import").into());
        }
        for _ in 0..32 {
            let (algorithm, generation, refs) = db.snapshot(|db| state(db, admission))?;
            if algorithm != format {
                return Err(invalid().into());
            }
            refs.check(edits)?;
            if commit(db, generation, edits)? {
                return Ok(());
            }
        }
        Err(io::Error::from(io::ErrorKind::WouldBlock).into())
    })
}

pub(super) fn list(path: &Path, history: bool, mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (_, generation) = current(db)?;
            if history {
                // The query limit spans continuations. Fit whole generations.
                let mut after = 0u64;
                while after < generation {
                    let through = after
                        .saturating_add(256 / MAX_CHANGES as u64)
                        .min(generation);
                    let args = [Arg::Value(Uint(after)), Arg::Value(Uint(through))];
                    db.query("history", &args, |row| {
                        writeln!(
                            out,
                            "{} {} {} {}",
                            number(&row, 0)?,
                            text(&row, 1)?,
                            text(&row, 2)?,
                            text(&row, 3)?
                        )?;
                        Ok(())
                    })?;
                    after = through;
                }
                Ok(())
            } else {
                let mut count = 0;
                db.query("heads", &[], |row| {
                    if count == refs::MAX_BRANCHES {
                        return Err(refs::Error::Limit.into());
                    }
                    count += 1;
                    writeln!(out, "{} {}", text(&row, 1)?, text(&row, 0)?)?;
                    Ok(())
                })
            }
        })
    })?;
    Ok(out.flush()?)
}

pub(super) fn upload(
    path: &Path,
    name: &str,
    input: impl Read,
    out: impl Write,
) -> Result<(), Failure> {
    if !refs::valid_branch(name) {
        return Err(Failure::BadBranch);
    }
    let (objects, format, id, digest) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let Head { id, digest } = branch(db, format, name)?.ok_or(Failure::MissingBranch)?;
            Ok((objects, format, id, digest))
        })
    })?;
    objects.upload(name, format, id, &digest, input, out)
}
