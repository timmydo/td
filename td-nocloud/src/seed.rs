//! A NoCloud seed (td-svc/DESIGN.md, "Instance metadata"): an ISO 9660
//! volume labelled `cidata` whose root holds `meta-data` and `user-data`,
//! named by Rock Ridge as `cloud-localds` and `genisoimage -volid cidata
//! -rock` write it, and the cloud-config text td-firstboot reads from it.
//! Every writer fills a caller's buffer and returns the length written.

/// What refused a seed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The caller's buffer is shorter than the output.
    Short,
    /// A file is longer than the guest reads.
    FileTooLarge,
    /// A name is not one hostname label.
    Name,
    /// A key is not one `ssh-ed25519` line with an optional plain comment.
    Key,
    /// More keys than the guest keeps.
    TooManyKeys,
}

impl Error {
    pub const fn message(self) -> &'static str {
        match self {
            Self::Short => "the seed's buffer is too short",
            Self::FileTooLarge => "a seed file exceeds 64 KiB",
            Self::Name => {
                "a seed name must be 1..=63 lowercase letters, digits or hyphens, \
                 starting with a letter and ending with a letter or digit"
            }
            Self::Key => {
                "a seed key must be `ssh-ed25519 BLOB [COMMENT]` with a printable \
                 ASCII comment of at most 256 bytes and no quote or backslash"
            }
            Self::TooManyKeys => "a seed carries at most 64 keys",
        }
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.message())
    }
}

impl core::error::Error for Error {}

/// An ISO 9660 logical sector.
pub const SECTOR: usize = 2048;
/// td-firstboot skips a seed file longer than this.
pub const MAX_FILE: usize = 64 * 1024;
/// td-firstboot keeps at most this many keys.
pub const MAX_KEYS: usize = 64;
/// td-firstboot drops a longer key comment.
pub const MAX_COMMENT: usize = 256;

const PVD: usize = 16;
const L_PATH_TABLE: usize = 18;
const M_PATH_TABLE: usize = 19;
const ROOT: usize = 20;
const FIRST_FILE: usize = 21;
/// 2026-01-01 00:00:00 UTC, in a directory record's seven bytes.
const RECORD_DATE: [u8; 7] = [126, 1, 1, 0, 0, 0, 0];
const DESCRIPTOR_DATE: &[u8; 17] = b"2026010100000000\0";
const FILE_MODE: u32 = 0o100_444;
const DIRECTORY_MODE: u32 = 0o040_555;
/// The first 25 base64 characters of an Ed25519 key blob, which its fixed
/// 19-byte head sets; the head's last two bits also hold the 26th to
/// `A`..=`P`.
const ED25519_BLOB_HEAD: &[u8] = b"AAAAC3NzaC1lZDI1NTE5AAAAI";
/// The base64 length of a 51-byte Ed25519 key blob.
const ED25519_BLOB_LEN: usize = 68;

/// The length of the image `write_image` writes for these files.
pub fn image_len(meta_data: &[u8], user_data: &[u8]) -> Result<usize, Error> {
    Ok(layout(meta_data, user_data)?.total * SECTOR)
}

struct Layout {
    meta: usize,
    user: usize,
    total: usize,
}

fn layout(meta_data: &[u8], user_data: &[u8]) -> Result<Layout, Error> {
    if meta_data.len() > MAX_FILE || user_data.len() > MAX_FILE {
        return Err(Error::FileTooLarge);
    }
    let sectors = |bytes: &[u8]| bytes.len().div_ceil(SECTOR).max(1);
    let meta = FIRST_FILE;
    let user = meta + sectors(meta_data);
    Ok(Layout {
        meta,
        user,
        total: user + sectors(user_data),
    })
}

/// Writes the seed holding `meta-data` and `user-data` at the head of
/// `out`, returning its length. Each file has its own run of sectors.
pub fn write_image(out: &mut [u8], meta_data: &[u8], user_data: &[u8]) -> Result<usize, Error> {
    let layout = layout(meta_data, user_data)?;
    let len = layout.total * SECTOR;
    let image = out.get_mut(..len).ok_or(Error::Short)?;
    image.fill(0);

    let pvd = PVD * SECTOR;
    put(image, pvd, b"\x01CD001\x01")?;
    padded(image, pvd + 8, b"LINUX", 32)?;
    padded(image, pvd + 40, b"cidata", 32)?;
    put(image, pvd + 80, &both32(layout.total))?;
    put(image, pvd + 120, &both16(1))?;
    put(image, pvd + 124, &both16(1))?;
    put(image, pvd + 128, &both16(SECTOR))?;
    put(image, pvd + 132, &both32(10))?;
    put(image, pvd + 140, &(L_PATH_TABLE as u32).to_le_bytes())?;
    put(image, pvd + 148, &(M_PATH_TABLE as u32).to_be_bytes())?;
    let mut entry = Record::new();
    put(
        image,
        pvd + 156,
        entry.write(&[0], ROOT, SECTOR, true, &[])?,
    )?;
    // Volume set, publisher, preparer and application identifiers, then
    // the copyright, abstract and bibliographic file identifiers.
    for (offset, length) in [(190, 128), (318, 128), (446, 128), (574, 128)] {
        padded(image, pvd + offset, b"", length)?;
    }
    for (offset, length) in [(702, 37), (739, 37), (776, 37)] {
        padded(image, pvd + offset, b"", length)?;
    }
    for offset in [813, 830, 847, 864] {
        put(image, pvd + offset, DESCRIPTOR_DATE)?;
    }
    put(image, pvd + 881, &[1])?;
    put(image, (PVD + 1) * SECTOR, b"\xffCD001\x01")?;

    let root = (ROOT as u32).to_le_bytes();
    let l_table = L_PATH_TABLE * SECTOR;
    put(image, l_table, &[1, 0])?;
    put(image, l_table + 2, &root)?;
    put(image, l_table + 6, &[1, 0])?;
    let m_table = M_PATH_TABLE * SECTOR;
    put(image, m_table, &[1, 0])?;
    put(image, m_table + 2, &(ROOT as u32).to_be_bytes())?;
    put(image, m_table + 6, &[0, 1])?;

    // "." carries SUSP's SP and the RRIP ER that announce Rock Ridge.
    let id = b"RRIP_1991A";
    let mut dot_use = [0u8; 7 + 8 + 10 + 36];
    put(&mut dot_use, 0, &[b'S', b'P', 7, 1, 0xbe, 0xef, 0])?;
    put(&mut dot_use, 7, &[b'E', b'R', 8 + id.len() as u8, 1])?;
    put(&mut dot_use, 11, &[id.len() as u8, 0, 0, 1])?;
    put(&mut dot_use, 15, id)?;
    put(&mut dot_use, 25, &px(DIRECTORY_MODE, 2))?;
    let mut at = ROOT * SECTOR;
    let directory_end = at + SECTOR;
    let mut append = |image: &mut [u8], record: &[u8]| -> Result<(), Error> {
        if at + record.len() > directory_end {
            return Err(Error::Short);
        }
        put(image, at, record)?;
        at += record.len();
        Ok(())
    };
    append(image, entry.write(&[0], ROOT, SECTOR, true, &dot_use)?)?;
    append(
        image,
        entry.write(&[1], ROOT, SECTOR, true, &px(DIRECTORY_MODE, 2))?,
    )?;
    // In ISO-name order.
    for (iso, name, bytes, extent) in [
        ("METADATA.;1", "meta-data", meta_data, layout.meta),
        ("USERDATA.;1", "user-data", user_data, layout.user),
    ] {
        let mut system_use = [0u8; 36 + 5 + 9];
        put(&mut system_use, 0, &px(FILE_MODE, 1))?;
        put(
            &mut system_use,
            36,
            &[b'N', b'M', 5 + name.len() as u8, 1, 0],
        )?;
        put(&mut system_use, 41, name.as_bytes())?;
        append(
            image,
            entry.write(iso.as_bytes(), extent, bytes.len(), false, &system_use)?,
        )?;
        put(image, extent * SECTOR, bytes)?;
    }
    Ok(len)
}

/// Writes `meta-data` naming the instance and its host. As with
/// `write_user_data`, the length returned is what was written; on an
/// error `out` may hold a partial file and nothing of it is meaningful.
pub fn write_meta_data(out: &mut [u8], instance_id: &str, hostname: &str) -> Result<usize, Error> {
    if !label(instance_id) || !label(hostname) {
        return Err(Error::Name);
    }
    let mut text = Text { out, len: 0 };
    text.push(b"instance-id: ")?;
    text.push(instance_id.as_bytes())?;
    text.push(b"\nlocal-hostname: ")?;
    text.push(hostname.as_bytes())?;
    text.push(b"\n")?;
    Ok(text.len)
}

/// Writes `#cloud-config` `user-data` naming the host and the keys that
/// admit the image's primary account. Each key is quoted, so a comment
/// holding YAML's `: ` or ` #` stays part of it.
pub fn write_user_data(out: &mut [u8], hostname: &str, keys: &[&str]) -> Result<usize, Error> {
    if !label(hostname) {
        return Err(Error::Name);
    }
    if keys.len() > MAX_KEYS {
        return Err(Error::TooManyKeys);
    }
    if !keys.iter().all(|key| ed25519_line(key)) {
        return Err(Error::Key);
    }
    let mut text = Text { out, len: 0 };
    text.push(b"#cloud-config\nhostname: ")?;
    text.push(hostname.as_bytes())?;
    text.push(b"\n")?;
    if !keys.is_empty() {
        text.push(b"ssh_authorized_keys:\n")?;
        for key in keys {
            text.push(b"  - \"")?;
            text.push(key.as_bytes())?;
            text.push(b"\"\n")?;
        }
    }
    Ok(text.len)
}

/// One hostname label as td-firstboot installs it.
fn label(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=63).contains(&bytes.len())
        && bytes.first().is_some_and(u8::is_ascii_lowercase)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// `ssh-ed25519`, one base64 Ed25519 blob and an optional comment that a
/// double-quoted YAML scalar carries unescaped.
fn ed25519_line(key: &str) -> bool {
    let Some(rest) = key.strip_prefix("ssh-ed25519 ") else {
        return false;
    };
    // td-firstboot trims the comment, so one with spaces to trim, or an
    // empty one after its separator, would not be the key it records.
    let (blob, comment) = match rest.split_once(' ') {
        Some((_, "")) => return false,
        Some(split) => split,
        None => (rest, ""),
    };
    let blob = blob.as_bytes();
    let base64 = |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/');
    blob.len() == ED25519_BLOB_LEN
        && blob.starts_with(ED25519_BLOB_HEAD)
        && blob
            .get(ED25519_BLOB_HEAD.len())
            .is_some_and(|byte| (b'A'..=b'P').contains(byte))
        && blob.iter().all(base64)
        && comment.len() <= MAX_COMMENT
        && !comment.starts_with(' ')
        && !comment.ends_with(' ')
        && comment
            .bytes()
            .all(|byte| (0x20..0x7f).contains(&byte) && byte != b'"' && byte != b'\\')
}

struct Text<'a> {
    out: &'a mut [u8],
    len: usize,
}

impl Text<'_> {
    fn push(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let end = self.len.checked_add(bytes.len()).ok_or(Error::Short)?;
        self.out
            .get_mut(self.len..end)
            .ok_or(Error::Short)?
            .copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }
}

/// Storage for one directory record, whose length is one byte.
struct Record {
    bytes: [u8; 255],
}

impl Record {
    const fn new() -> Self {
        Self { bytes: [0; 255] }
    }

    /// One directory record, padded to even length after its name, then
    /// its system use area, padded to even length again.
    fn write(
        &mut self,
        name: &[u8],
        extent: usize,
        size: usize,
        directory: bool,
        system_use: &[u8],
    ) -> Result<&[u8], Error> {
        self.bytes.fill(0);
        let name_len = u8::try_from(name.len()).map_err(|_| Error::Short)?;
        put(&mut self.bytes, 2, &both32(extent))?;
        put(&mut self.bytes, 10, &both32(size))?;
        put(&mut self.bytes, 18, &RECORD_DATE)?;
        put(&mut self.bytes, 25, &[u8::from(directory) * 2, 0, 0])?;
        put(&mut self.bytes, 28, &both16(1))?;
        put(&mut self.bytes, 32, &[name_len])?;
        put(&mut self.bytes, 33, name)?;
        let use_at = (33 + name.len()).next_multiple_of(2);
        put(&mut self.bytes, use_at, system_use)?;
        let len = (use_at + system_use.len()).next_multiple_of(2);
        let record = self.bytes.get_mut(..len).ok_or(Error::Short)?;
        if let Some(first) = record.first_mut() {
            *first = len as u8;
        }
        Ok(record)
    }
}

fn put(buffer: &mut [u8], offset: usize, bytes: &[u8]) -> Result<(), Error> {
    let end = offset.checked_add(bytes.len()).ok_or(Error::Short)?;
    buffer
        .get_mut(offset..end)
        .ok_or(Error::Short)?
        .copy_from_slice(bytes);
    Ok(())
}

/// `text` in a field of `length` bytes padded with spaces.
fn padded(buffer: &mut [u8], offset: usize, text: &[u8], length: usize) -> Result<(), Error> {
    let end = offset.checked_add(length).ok_or(Error::Short)?;
    let field = buffer.get_mut(offset..end).ok_or(Error::Short)?;
    field.fill(b' ');
    put(field, 0, text)
}

/// Both-byte-order 16-bit field. Every value here is below 65536.
fn both16(value: usize) -> [u8; 4] {
    let [low, high] = (value as u16).to_le_bytes();
    [low, high, high, low]
}

/// Both-byte-order 32-bit field. Every value here is below 2^32.
fn both32(value: usize) -> [u8; 8] {
    let [a, b, c, d] = (value as u32).to_le_bytes();
    [a, b, c, d, d, c, b, a]
}

/// Rock Ridge's POSIX attributes: mode, links, root's UID and GID.
fn px(mode: u32, links: u32) -> [u8; 36] {
    let mut entry = [0u8; 36];
    let (head, fields) = entry.split_at_mut(4);
    head.copy_from_slice(&[b'P', b'X', 36, 1]);
    for (field, value) in fields
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip([mode, links, 0, 0])
    {
        field.copy_from_slice(&both32(value as usize));
    }
    entry
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBk8PMuJiH7P0Tt0hXt7cFQ6VJHe5N8DYUrC3rVDuWeX";

    fn image(meta: &[u8], user: &[u8]) -> Vec<u8> {
        let mut out = vec![0xa5; image_len(meta, user).unwrap() + 3];
        let len = write_image(&mut out, meta, user).unwrap();
        assert_eq!(len, image_len(meta, user).unwrap());
        assert_eq!(out[len..], [0xa5; 3], "wrote past its length");
        out.truncate(len);
        out
    }

    /// What td-firstboot's probe reads, and what Linux's isofs walks to the
    /// two Rock Ridge names.
    #[test]
    fn the_seed_is_a_cidata_volume_naming_both_files() {
        let user = [b'x'; 3000];
        let image = image(b"local-hostname: a\n", &user);
        // Two files, the second two sectors.
        assert_eq!(image.len(), (FIRST_FILE + 3) * SECTOR);
        let pvd = &image[PVD * SECTOR..(PVD + 1) * SECTOR];
        assert_eq!(&pvd[..7], b"\x01CD001\x01");
        assert_eq!(&pvd[40..46], b"cidata");
        assert!(pvd[46..72].iter().all(|byte| *byte == b' '));
        assert_eq!(&pvd[80..88], &both32(FIRST_FILE + 3));
        assert_eq!(
            &image[(PVD + 1) * SECTOR..(PVD + 1) * SECTOR + 7],
            b"\xffCD001\x01"
        );
        // The root record names sector 20.
        assert_eq!(&pvd[156 + 2..156 + 10], &both32(ROOT));
        let root = &image[ROOT * SECTOR..(ROOT + 1) * SECTOR];
        let mut at = 0;
        let mut names = Vec::new();
        while root[at] != 0 {
            let length = usize::from(root[at]);
            assert_eq!(length % 2, 0);
            let record = &root[at..at + length];
            let name_len = usize::from(record[32]);
            let mut use_at = 33 + name_len + (33 + name_len) % 2;
            if at == 0 {
                assert_eq!(
                    &record[use_at..use_at + 7],
                    &[b'S', b'P', 7, 1, 0xbe, 0xef, 0]
                );
            }
            while use_at + 4 <= length {
                let entry_len = usize::from(record[use_at + 2]);
                if entry_len < 4 {
                    break;
                }
                if &record[use_at..use_at + 2] == b"NM" {
                    names.push(
                        String::from_utf8(record[use_at + 5..use_at + entry_len].to_vec()).unwrap(),
                    );
                    let extent = u32::from_le_bytes(record[2..6].try_into().unwrap()) as usize;
                    let size = u32::from_le_bytes(record[10..14].try_into().unwrap()) as usize;
                    let body = &image[extent * SECTOR..extent * SECTOR + size];
                    assert!(body == b"local-hostname: a\n" || body == user);
                }
                use_at += entry_len;
            }
            at += length;
        }
        assert_eq!(names, ["meta-data", "user-data"]);
    }

    #[test]
    fn empty_files_still_take_a_sector_and_bounds_refuse() {
        assert_eq!(image(b"", b"").len(), (FIRST_FILE + 2) * SECTOR);
        let len = image_len(b"a", b"b").unwrap();
        assert_eq!(
            write_image(&mut vec![0; len - 1], b"a", b"b"),
            Err(Error::Short)
        );
        let large = vec![b'a'; MAX_FILE + 1];
        assert_eq!(image_len(&large, b""), Err(Error::FileTooLarge));
        assert_eq!(
            write_image(&mut vec![0; 1 << 20], b"", &large),
            Err(Error::FileTooLarge)
        );
        assert_eq!(image(&large[1..], b"").len(), (FIRST_FILE + 33) * SECTOR);
    }

    #[test]
    fn cloud_config_names_the_host_and_quotes_each_key() {
        let mut out = [0u8; 512];
        let len = write_meta_data(&mut out, "issue-42", "issue-42").unwrap();
        assert_eq!(
            &out[..len],
            b"instance-id: issue-42\nlocal-hostname: issue-42\n"
        );
        let commented = format!("{KEY} alex@laptop: #1");
        let len = write_user_data(&mut out, "issue-42", &[KEY, &commented]).unwrap();
        assert_eq!(
            std::str::from_utf8(&out[..len]).unwrap(),
            format!(
                "#cloud-config\nhostname: issue-42\nssh_authorized_keys:\n  \
                 - \"{KEY}\"\n  - \"{commented}\"\n"
            )
        );
        let len = write_user_data(&mut out, "a", &[]).unwrap();
        assert_eq!(&out[..len], b"#cloud-config\nhostname: a\n");
        assert_eq!(
            write_user_data(&mut out[..20], "a", &[KEY]),
            Err(Error::Short)
        );
        assert_eq!(
            write_meta_data(&mut out[..46], "issue-42", "issue-42"),
            Err(Error::Short)
        );
    }

    #[test]
    fn names_and_keys_the_guest_would_not_record_are_refused() {
        let mut out = [0u8; 8192];
        for name in ["", "A", "1a", "-a", "a-", "a.b", "a_b", "a b", "\u{e9}"] {
            assert_eq!(write_meta_data(&mut out, name, "a"), Err(Error::Name));
            assert_eq!(write_meta_data(&mut out, "a", name), Err(Error::Name));
            assert_eq!(write_user_data(&mut out, name, &[]), Err(Error::Name));
        }
        let long = "a".repeat(64);
        assert_eq!(write_user_data(&mut out, &long, &[]), Err(Error::Name));
        assert!(write_user_data(&mut out, &long[1..], &[]).is_ok());
        let blob = &KEY["ssh-ed25519 ".len()..];
        let comment = "c".repeat(MAX_COMMENT);
        assert!(write_user_data(&mut out, "a", &[&format!("{KEY} {comment}")]).is_ok());
        // The 26th character holds the key length's last two bits.
        let length = |c: char| format!("ssh-ed25519 {}{c}{}", &blob[..25], &blob[26..]);
        for c in ['A', 'P'] {
            assert!(write_user_data(&mut out, "a", &[&length(c)]).is_ok());
        }
        for c in ['Q', 'g', '/'] {
            assert_eq!(
                write_user_data(&mut out, "a", &[&length(c)]),
                Err(Error::Key)
            );
        }
        for key in [
            format!("{KEY} {comment}c"),
            format!("ssh-rsa {blob}"),
            format!("ssh-ed25519  {blob}"),
            format!("{KEY} "),
            format!("{KEY}  two"),
            format!("{KEY} trailing "),
            format!("{KEY} \"quoted\""),
            format!("{KEY} back\\slash"),
            format!("{KEY} tab\t"),
            format!("{KEY} new\nline"),
            format!("{KEY}A"),
            KEY[..KEY.len() - 1].to_string(),
            format!("ssh-ed25519 AAAAB3{}", &blob[6..]),
            format!("ssh-ed25519 {}=", &blob[..67]),
        ] {
            assert_eq!(
                write_user_data(&mut out, "a", &[&key]),
                Err(Error::Key),
                "{key:?}"
            );
        }
        let keys = [KEY; MAX_KEYS + 1];
        assert_eq!(
            write_user_data(&mut out, "a", &keys),
            Err(Error::TooManyKeys)
        );
        assert!(write_user_data(&mut out[..], "a", &keys[1..]).is_ok());
    }
}
