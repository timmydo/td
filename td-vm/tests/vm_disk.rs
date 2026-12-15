use std::{
    fs::{self, File},
    io,
    os::unix::fs::FileExt,
};
use td_vm::{
    disk::{copy_raw, lock_idle},
    template::disk_digest,
};

#[test]
fn writers_exclude_managers_and_template_copies() -> io::Result<()> {
    let root = td_fs::TempDir::new("disk-lock")?;
    let disk = root.join("image");
    let dest = root.join("copy");
    fs::write(&disk, [0; 512])?;
    let lock = lock_idle(&disk)?;
    assert!(lock_idle(&disk).is_err());
    assert!(copy_raw(&disk, &dest).is_err());
    assert!(!dest.exists());
    drop(lock);
    copy_raw(&disk, &dest)?;
    assert!(copy_raw(&disk, &dest).is_err());
    Ok(())
}

#[test]
fn digest_distinguishes_size_offset_and_partial_last_chunk() -> io::Result<()> {
    let root = td_fs::TempDir::new("disk-hash")?;
    let path = root.join("disk");
    let disk = File::create_new(&path)?;
    let hash = || disk_digest(File::open(&path)?);
    assert!(hash().is_err());
    disk.set_len(131072)?;
    let empty = hash()?;
    disk.write_all_at(&[0; 65536], 0)?;
    assert_eq!(empty, hash()?);
    disk.write_all_at(b"x", 0)?;
    let first = hash()?;
    assert_ne!(first, empty);
    disk.write_all_at(&[0], 0)?;
    disk.write_all_at(b"x", 65536)?;
    assert_ne!(first, hash()?);
    disk.set_len(65536 + 512)?;
    let tail = hash()?;
    disk.write_all_at(b"y", 65536 + 511)?;
    assert_ne!(tail, hash()?);
    disk.set_len(65536)?;
    assert_ne!(empty, hash()?);
    Ok(())
}
