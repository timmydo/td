use std::{
    fs::{self, File},
    io,
    path::Path,
};
use td_vm::{
    sha256,
    template::{disk_digest, IMAGE, INITRD, KERNEL, MANIFEST},
};

pub fn source(dir: &Path, kernel: &[u8], initrd: &[u8]) -> io::Result<()> {
    fs::create_dir(dir)?;
    fs::write(dir.join(KERNEL), kernel)?;
    fs::write(dir.join(INITRD), initrd)?;
    let disk = dir.join(IMAGE);
    File::create_new(&disk)?.set_len(4 << 20)?;
    let hash = sha256::to_base16(&disk_digest(File::open(disk)?)?);
    fs::write(
        dir.join(MANIFEST),
        format!(
            "{}  {KERNEL}\n{}  {INITRD}\n{hash}  {IMAGE}\n",
            sha256::hex_digest(kernel),
            sha256::hex_digest(initrd)
        ),
    )
}
