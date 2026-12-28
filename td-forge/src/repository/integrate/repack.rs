//! The operator's consolidation of main's stored history into one pack.
use super::*;

/// `repack-main REPO`: print the bytes main's packs held and hold now.
pub(super) fn run(
    admission: &(impl Reservations + Sync),
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    if args.next().is_some() {
        return Err(Failure::Usage);
    }
    let (ready, objects, format, head) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let head = branch(admission, db, format, MAIN)?.ok_or(Failure::MissingBranch)?;
            Ok((db.ready, objects, format, head))
        })
    })?;
    let mut buf = [0; 64];
    let spelling = format_into(&mut buf, format_args!("{}", head.id)).map_err(|_| invalid())?;
    let tip = td_git::Tip::from_ref(format, spelling, MAIN).ok_or_else(invalid)?;
    let Some((pack, replaced)) = objects.repack(admission, &head, tip)? else {
        return Err(Failure::Packed);
    };
    crash_point();
    connect(|db| {
        if db.ready.store_id != ready.store_id || db.ready.store_epoch != ready.store_epoch {
            return Err(refs::Error::Stale.into());
        }
        let advance = db.statement("advance")?;
        let statement = db.statement("repack_main")?;
        for _ in 0..32 {
            let (_, previous) = current(db)?;
            let g = previous.checked_add(1).ok_or_else(invalid)?;
            let committed = db.txn(&[
                CallIn {
                    statement: advance,
                    args: &[Arg::Value(Uint(previous))],
                },
                CallIn {
                    statement,
                    args: &[
                        Arg::Value(Uint(g)),
                        Arg::Value(Text(spelling)),
                        Arg::Value(Bytes(&head.digest)),
                        Arg::Value(Uint(head.series)),
                        Arg::Value(Bytes(&pack.digest)),
                        Arg::Value(Uint(pack.size)),
                    ],
                },
            ])?;
            if committed {
                return Ok(());
            }
        }
        Err(io::Error::from(io::ErrorKind::WouldBlock).into())
    })?;
    // What was refused for want of room is tried again, and says so until then.
    if let Err(e) = notes::NO_ROOM.clear_all(path) {
        let mut err = io::stderr().lock();
        let _ =
            err.write_all(b"td-forge: main is repacked, but not the notes of its room removed: ");
        let _ = crate::report(&e, &mut err);
    }
    writeln!(out, "{replaced} {}", pack.size)?;
    Ok(out.flush()?)
}

// Debug builds only: stop as a crash would once the pack is durable and
// before main references it, for the interruption test.
fn crash_point() {
    #[cfg(debug_assertions)]
    if std::env::var_os("TD_FORGE_TEST_REPACK_CRASH").is_some() {
        std::process::exit(71);
    }
}
