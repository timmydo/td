//! How much of the machine main's history takes.
use super::*;

/// `main-size REPO`: main's packs, objects and links, the memory their
/// verification takes and may take, and how full that makes the forge.
pub(super) fn run(
    admission: &(impl Reservations + Sync),
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    if args.next().is_some() {
        return Err(Failure::Usage);
    }
    let (objects, format, head) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let head = branch(admission, db, format, MAIN)?.ok_or(Failure::MissingBranch)?;
            Ok((objects, format, head))
        })
    })?;
    let mut buf = [0; 64];
    let spelling = format_into(&mut buf, format_args!("{}", head.id)).map_err(|_| invalid())?;
    let tip = td_git::Tip::from_ref(format, spelling, MAIN).ok_or_else(invalid)?;
    let room = objects.room(admission, &head, tip)?;
    writeln!(
        out,
        "pack_bytes {}\nobjects {}\nlinks {}\nmemory_needed_bytes {}\nmemory_allowed_bytes {}\nfull_percent {}",
        room.bytes,
        room.objects,
        room.links,
        room.needed(),
        room.allowed,
        room.full_percent(),
    )?;
    Ok(out.flush()?)
}
