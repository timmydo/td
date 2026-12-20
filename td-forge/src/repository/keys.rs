//! Delegated SSH keys in the store, the only record of who may log in
//! as a delegate. Each change is one transaction. Keys belong to the
//! store, so these commands work before `init`.
use super::*;
use crate::keys::{self, Fingerprint, Key, Line, Selector, Utc, MAX_KEYS, MAX_ROLE};

/// The longest file the import reads, td-sshd's own key file limit.
const MAX_IMPORT: usize = 256 << 10;

struct Row<'a> {
    key: Key,
    role: &'a str,
    label: &'a str,
    added_by: &'a str,
    added_at: i64,
}

fn row<'a>(row: &td_db_client::wire::Row<'a>) -> Result<Row<'a>, Failure> {
    let Some(Value::Time(added_at)) = row.get(4) else {
        return Err(invalid().into());
    };
    Ok(Row {
        key: Key(bytes::<32>(row, 0)?),
        role: text(row, 1)?,
        label: text(row, 2)?,
        added_by: text(row, 3)?,
        added_at,
    })
}

fn each(db: &mut Db<'_>, mut f: impl FnMut(Row<'_>) -> Result<(), Failure>) -> Result<(), Failure> {
    db.query("delegated_keys", &[], |r| f(row(&r)?))
}

// The transaction refuses a repeated key and a full table itself.
fn add(role: &str, key: Key, label: &str, actor: &str) -> Result<(), Failure> {
    connect(|db| {
        let call = CallIn {
            statement: db.statement("add_key")?,
            args: &[
                Arg::Value(Bytes(&key.0)),
                Arg::Value(Text(role)),
                Arg::Value(Text(label)),
                Arg::Value(Text(actor)),
            ],
        };
        match db.txn(&[call]) {
            Err(Failure::Refs(refs::Error::Stale)) => Err(Failure::KeyExists),
            result => result.map(drop),
        }
    })
}

fn remove(selector: &Selector) -> Result<(), Failure> {
    connect(|db| {
        let mut found = None;
        db.snapshot(|db| {
            each(db, |r| {
                if selector.matches(&r.key) {
                    found = Some(r.key);
                }
                Ok(())
            })
        })?;
        let key = found.ok_or(Failure::MissingKey)?;
        let call = CallIn {
            statement: db.statement("remove_key")?,
            args: &[Arg::Value(Bytes(&key.0))],
        };
        match db.txn(&[call]) {
            Err(Failure::Refs(refs::Error::Stale)) => Err(Failure::MissingKey),
            result => result.map(drop),
        }
    })
}

fn list(mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        db.snapshot(|db| {
            each(db, |r| {
                let label = if r.label.is_empty() { "-" } else { r.label };
                writeln!(
                    out,
                    "{} {} {label} {} {}",
                    Fingerprint(r.key.digest()),
                    r.role,
                    r.added_by,
                    Utc(r.added_at)
                )?;
                Ok(())
            })
        })
    })?;
    Ok(out.flush()?)
}

// The import's input. A missing file is an empty list.
fn read_old(admission: &impl Reservations, file: &Path) -> Result<Vec<u8>, Failure> {
    let mut data = td_alloc::filled_vec(admission, MAX_IMPORT + 1, 0u8)
        .map_err(|_| refs::Error::Allocation)?;
    let source = match td_fs::open_real_file(file, "authorized keys") {
        Ok((source, _)) => source,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            data.clear();
            return Ok(data);
        }
        Err(e) => return Err(e.into()),
    };
    let n = io::copy(
        &mut source.take(data.len() as u64),
        &mut data.as_mut_slice(),
    )? as usize;
    if n > MAX_IMPORT {
        return Err(refs::Error::Limit.into());
    }
    data.truncate(n);
    Ok(data)
}

/// Reads of the store an import makes before it gives up, each after a
/// transaction that keys added meanwhile refused.
const IMPORT_ATTEMPTS: usize = 3;

/// Import the keys the replaced whole-file command left in `file`, once
/// per store. Lines outside the grammar and repeated keys are reported
/// and skipped rather than stopping the forge. Succeeds only once the
/// marker is committed, so `sync` never replaces an unimported file.
fn import(admission: &impl Reservations, db: &mut Db<'_>, file: &Path) -> Result<(), Failure> {
    for _ in 0..IMPORT_ATTEMPTS {
        if attempt(admission, db, file)? {
            return Ok(());
        }
    }
    Err(refs::Error::Stale.into())
}

// Whether the marker is committed after one read and transaction.
fn attempt(admission: &impl Reservations, db: &mut Db<'_>, file: &Path) -> Result<bool, Failure> {
    let mut imported = false;
    // Keys added before the first sync stay; the import adds around them.
    let mut stored: Vec<Key> =
        td_alloc::with_capacity_in(admission, MAX_KEYS).map_err(|_| refs::Error::Allocation)?;
    db.snapshot(|db| {
        db.query("key_import", &[], |_| {
            imported = true;
            Ok(())
        })?;
        each(db, |r| {
            td_alloc::push_in(admission, &mut stored, r.key)
                .map_err(|_| refs::Error::Allocation.into())
        })
    })?;
    if imported {
        return Ok(true);
    }
    let data = read_old(admission, file)?;
    let text = std::str::from_utf8(&data).map_err(|_| invalid())?;
    let room = MAX_KEYS.saturating_sub(stored.len());
    let mut rows: Vec<(&str, Key)> =
        td_alloc::with_capacity_in(admission, room).map_err(|_| refs::Error::Allocation)?;
    for (i, line) in text.lines().enumerate() {
        let Some((role, key)) = keys::import_line(line) else {
            eprintln!("td-forge: skipped delegated key line {}", i + 1);
            continue;
        };
        if stored.contains(&key) {
            eprintln!(
                "td-forge: skipped an already delegated key on line {}",
                i + 1
            );
        } else if rows.iter().any(|(_, k)| *k == key) {
            eprintln!("td-forge: skipped a repeated key on line {}", i + 1);
        } else if rows.len() >= room {
            eprintln!("td-forge: skipped line {} past {MAX_KEYS} keys", i + 1);
        } else {
            td_alloc::push_in(admission, &mut rows, (role, key))
                .map_err(|_| refs::Error::Allocation)?;
        }
    }
    let args: Vec<[Arg<'_>; 2]> = {
        let mut args = td_alloc::with_capacity_in(admission, rows.len())
            .map_err(|_| refs::Error::Allocation)?;
        for (role, key) in &rows {
            td_alloc::push_in(
                admission,
                &mut args,
                [Arg::Value(Bytes(&key.0)), Arg::Value(Text(role))],
            )
            .map_err(|_| refs::Error::Allocation)?;
        }
        args
    };
    let count = [Arg::Value(Uint(rows.len() as u64))];
    let insert = db.statement("import_key")?;
    let mut calls = td_alloc::with_capacity_in(admission, rows.len() + 1)
        .map_err(|_| refs::Error::Allocation)?;
    for args in &args {
        td_alloc::push_in(
            admission,
            &mut calls,
            CallIn {
                statement: insert,
                args,
            },
        )
        .map_err(|_| refs::Error::Allocation)?;
    }
    td_alloc::push_in(
        admission,
        &mut calls,
        CallIn {
            statement: db.statement("finish_key_import")?,
            args: &count,
        },
    )
    .map_err(|_| refs::Error::Allocation)?;
    match db.txn(&calls) {
        // Another import committed first, or keys added meanwhile left
        // no room: read again.
        Err(Failure::Refs(refs::Error::Stale | refs::Error::Limit)) => Ok(false),
        result => result.map(|_| true),
    }
}

/// Import once, then replace `file` with the lines the table derives, in
/// key order. The store is the only source of truth; the file follows it.
/// One sync at a time per directory, each reading the store after taking
/// the lock, so an earlier snapshot never replaces a later one.
fn sync(admission: &impl Reservations, file: &Path) -> Result<(), Failure> {
    let parent = file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or(Failure::Usage)?;
    td_fs::private_dir(parent)?;
    let lock = directory(parent)?;
    lock.lock()?;
    let lines = connect(|db| {
        import(admission, db, file)?;
        let mut lines = td_alloc::with_capacity_in(admission, MAX_KEYS * (MAX_ROLE + 101))
            .map_err(|_| refs::Error::Allocation)?;
        db.snapshot(|db| {
            each(db, |r| {
                let mut buf = [0; MAX_ROLE + 101];
                let line = format_into(&mut buf, format_args!("{}", Line(r.role, r.key)))
                    .map_err(|_| invalid())?;
                td_alloc::extend_from_slice_in(admission, &mut lines, line.as_bytes())
                    .map_err(|_| refs::Error::Allocation)?;
                Ok(())
            })
        })?;
        Ok(lines)
    })?;
    td_fs::replace(file, &lines, 0o600)?;
    drop(lock);
    Ok(())
}

pub(crate) fn run(
    admission: &impl Reservations,
    op: &str,
    mut args: impl Iterator<Item = OsString>,
    out: impl Write,
) -> Result<(), Failure> {
    let mut words = [""; 9];
    let mut owned: [Option<OsString>; 9] = Default::default();
    for slot in &mut owned {
        *slot = args.next();
    }
    if args.next().is_some() {
        return Err(Failure::Usage);
    }
    let mut n = 0;
    for (word, value) in words.iter_mut().zip(owned.iter().flatten()) {
        *word = value.to_str().ok_or(Failure::Usage)?;
        n += 1;
    }
    let words = words.get(..n).ok_or(Failure::Usage)?;
    match (op, words) {
        ("add-key", words) => {
            let mut buf = [0; MAX_ROLE];
            let (role, key, label) = keys::add_request(words, &mut buf).ok_or(Failure::Usage)?;
            add(role, key, label, "operator")
        }
        ("remove-key", [selector]) => remove(&Selector::parse(selector).ok_or(Failure::Usage)?),
        ("list-keys", []) => list(out),
        ("sync-keys", [file]) if Path::new(file).is_absolute() => sync(admission, Path::new(file)),
        _ => Err(Failure::Usage),
    }
}

/// Each delegated key's role, key and label, from one snapshot.
pub(super) fn each_key(
    mut f: impl FnMut(&str, Key, &str) -> Result<(), Failure>,
) -> Result<(), Failure> {
    connect(|db| db.snapshot(|db| each(db, |r| f(r.role, r.key, r.label))))
}
