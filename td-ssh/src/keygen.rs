//! `ssh-keygen`'s subset td uses: generation, public-half and fingerprint
//! reporting, and SSHSIG signatures (DESIGN.md section 6).

use crate::error::{diagnostic, primary_output, single_line, Error, Result};
use crate::keyfile::{wipe_text, PrivateKey, PrivateKeyFile, PublicKey};
use crate::prompt::Prompter;
use crate::signature::Material;
use crate::wire::{Reader, Writer};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use td_primitives::sha::{Digest, Sha512};

const SIG_MAGIC: &[u8] = b"SSHSIG";
const SIG_VERSION: u32 = 1;
const SIG_HASH: &str = "sha512";
const SIG_BEGIN: &str = "-----BEGIN SSH SIGNATURE-----";
const SIG_END: &str = "-----END SSH SIGNATURE-----";
const MAX_FILE: u64 = 64 * 1024;
const USAGE: &str = "usage: ssh-keygen [-q] -t ed25519|mldsa87-p384|mldsa87-ed448 -N '' [-C comment] [-f file]\n       ssh-keygen -y [-P pass] -f file\n       ssh-keygen -l [-E sha256] -f file\n       ssh-keygen -Y sign -n namespace -f key [file]\n       ssh-keygen -Y verify -n namespace -I identity -f allowed -s signature";

#[derive(Default, Debug)]
struct Arguments {
    generate_type: Option<String>,
    new_passphrase: Option<String>,
    /// `-P`, for `-y` alone: td-firstboot and td-vm-guest pass `-P ''` so that
    /// a protected key fails rather than prompting on a closed stdin.
    old_passphrase: Option<String>,
    comment: Option<String>,
    file: Option<PathBuf>,
    print_public: bool,
    fingerprint: bool,
    hash_name: Option<String>,
    quiet: bool,
    sign_action: Option<String>,
    namespace: Option<String>,
    identity: Option<String>,
    signature: Option<PathBuf>,
    /// File names, which like `-f` and `-s` may be any bytes.
    positional: Vec<PathBuf>,
}

const VALUE_FLAGS: &[u8] = b"tNPCfEYnIs";

fn parse(args: &[OsString]) -> Result<Arguments> {
    let mut parsed = Arguments::default();
    let mut index = 0usize;
    while let Some(arg) = args.get(index) {
        index += 1;
        let bytes = arg.as_bytes();
        if !bytes.starts_with(b"-") || bytes == b"-" {
            parsed.positional.push(PathBuf::from(arg));
            continue;
        }
        for (at, flag) in bytes.iter().copied().enumerate().skip(1) {
            if VALUE_FLAGS.contains(&flag) {
                let attached = bytes.get(at + 1..).unwrap_or_default();
                let value = if attached.is_empty() {
                    let value = args.get(index).ok_or_else(|| {
                        Error::refused(format!("option -{} needs a value", flag.escape_ascii()))
                    })?;
                    index += 1;
                    value.as_os_str()
                } else {
                    OsStr::from_bytes(attached)
                };
                let text = || {
                    value.to_str().map(str::to_string).ok_or_else(|| {
                        Error::refused(format!("option -{}: not UTF-8", flag.escape_ascii()))
                    })
                };
                match flag {
                    b't' => parsed.generate_type = Some(text()?),
                    b'N' => parsed.new_passphrase = Some(text()?),
                    b'P' => parsed.old_passphrase = Some(text()?),
                    b'C' => parsed.comment = Some(text()?),
                    b'f' => parsed.file = Some(PathBuf::from(value)),
                    b'E' => parsed.hash_name = Some(text()?),
                    b'Y' => parsed.sign_action = Some(text()?),
                    b'n' => parsed.namespace = Some(text()?),
                    b'I' => parsed.identity = Some(text()?),
                    _ => parsed.signature = Some(PathBuf::from(value)),
                }
                break;
            }
            match flag {
                b'y' => parsed.print_public = true,
                b'l' => parsed.fingerprint = true,
                b'q' => parsed.quiet = true,
                other => {
                    return Err(Error::refused(format!(
                        "unknown option -- {}\n{USAGE}",
                        other.escape_ascii()
                    )))
                }
            }
        }
    }
    Ok(parsed)
}

fn read_bounded(admission: &td_alloc::Alloc, path: &Path) -> Result<String> {
    let located = |e: io::Error| match e.kind() {
        io::ErrorKind::OutOfMemory => Error::Io(e),
        io::ErrorKind::FileTooLarge => {
            Error::refused_in(admission, format_args!("{}: too large", path.display()))
        }
        _ => Error::refused_in(admission, format_args!("{}: {e}", path.display())),
    };
    let mut file = File::open(path).map_err(located)?;
    let mut bytes = crate::keyfile::read_bounded_bytes(admission, &mut file, MAX_FILE as usize)
        .map_err(located)?;
    String::from_utf8(std::mem::take(&mut bytes.0)).map_err(|e| {
        drop(crate::wire::Wiped(e.into_bytes()));
        located(io::ErrorKind::InvalidData.into())
    })
}

fn required_file(arguments: &Arguments) -> Result<&Path> {
    arguments
        .file
        .as_deref()
        .ok_or_else(|| Error::refused(USAGE))
}

/// `/dev/random`: early in boot, a host key waits for the kernel's CRNG to be
/// seeded, and after that never.
fn random(out: &mut [u8]) -> Result<()> {
    File::open("/dev/random")
        .and_then(|mut file| file.read_exact(out))
        .map_err(|error| Error::refused(format!("reading entropy: {error}")))
}

/// Created exclusively, so nothing else can be holding the path open. What this
/// call created, it removes again if it cannot finish writing.
fn write_new(path: &Path, text: &str, mode: u32) -> Result<()> {
    let refuse = |error: io::Error| Error::refused(format!("{}: {error}", path.display()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(refuse)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    if written.is_err() {
        let _ = fs::remove_file(path);
    }
    written.map_err(refuse)
}

/// Private then public, so no public half ever names a key that is not there,
/// and a public half that cannot be written takes the private one with it.
fn write_pair(path: &Path, private: &str, public_path: &Path, public: &str) -> Result<()> {
    write_new(path, private, 0o600)?;
    let written = write_new(public_path, public, 0o644);
    if written.is_err() {
        let _ = fs::remove_file(path);
    }
    written
}

/// Refuses before any secret is made, with both targets checked first, so a
/// failure leaves no partial pair.
fn generate(admission: &impl td_alloc::Reservations, arguments: &Arguments) -> Result<i32> {
    // Stock would prompt without `-N`. Here that would be a promise of protection
    // this tool cannot keep, so an unprotected key is asked for by name.
    if arguments.new_passphrase.as_deref() != Some("") {
        return Err(Error::refused(
            "td-ssh-keygen writes only unprotected keys: say so with -N ''",
        ));
    }
    let key_type = arguments.generate_type.as_deref().unwrap_or("ed25519");
    if !matches!(key_type, "ed25519" | "mldsa87-p384" | "mldsa87-ed448") {
        return Err(Error::refused(format!(
            "unknown key type {key_type}: td-ssh-keygen generates ed25519, mldsa87-p384 or mldsa87-ed448"
        )));
    }
    let default_path;
    let path = match arguments.file.as_deref() {
        Some(path) => path,
        None => {
            default_path = default_key_path(admission, key_type)?;
            if let Some(created) = create_default_directory(&default_path)? {
                if !arguments.quiet {
                    let message = td_alloc::format_in(
                        admission,
                        format_args!("Created directory '{}'.\n", created.display()),
                    )
                    .map_err(|_| td_alloc::Error)?;
                    primary_output(&message)?;
                }
            }
            default_path.as_path()
        }
    };
    let public_path = path_suffix_in(admission, path, b".pub")?;
    for target in [path, &public_path] {
        // No following: a dangling symlink is a name `create_new` would refuse.
        if fs::symlink_metadata(target).is_ok() {
            return Err(Error::refused(format!(
                "{} already exists.",
                target.display()
            )));
        }
    }
    let mut seed = crate::kex::Secret32([0; 32]);
    random(&mut seed.0)?;
    let mut check = [0u8; 4];
    random(&mut check)?;
    let default;
    let comment = match arguments.comment.as_deref() {
        Some(comment) => comment,
        None => {
            default = default_comment(admission)?;
            &default
        }
    };
    let key = match key_type {
        "mldsa87-p384" => PrivateKey::generate_composite(admission, &seed.0, comment, random),
        "mldsa87-ed448" => PrivateKey::generate_ed448(admission, &seed.0, comment, random),
        _ => PrivateKey::from_seed_in(admission, &seed.0, comment),
    };
    drop(seed);
    let key = key?;
    let public = key.public();
    let blob = public.key.blob_in(admission)?;
    let line = public.line_for_blob(admission, &blob)?;
    let report = if arguments.quiet {
        None
    } else {
        let mut report = String::new();
        let paths = path
            .as_os_str()
            .len()
            .saturating_add(public_path.as_os_str().len());
        // Display can replace each non-UTF-8 byte with a three-byte character.
        let capacity = paths
            .saturating_mul(3)
            .saturating_add(comment.len())
            .saturating_add(192);
        td_alloc::reserve_string_in(admission, &mut report, capacity)?;
        td_alloc::write_fmt_in(admission, &mut report, format_args!(
            "Your identification has been saved in {}\nYour public key has been saved in {}\nThe key fingerprint is:\n{} {comment}\n",
            path.display(), public_path.display(), crate::keyfile::fingerprint(&blob)
        )).map_err(|_| td_alloc::Error)?;
        Some(report)
    };
    let text = key.to_file_in(admission, u32::from_be_bytes(check))?;
    let written = write_pair(path, &text, &public_path, &line);
    wipe_text(text);
    written?;
    if let Some(report) = report {
        primary_output(&report)?;
    }
    Ok(0)
}

fn default_key_path(admission: &impl td_alloc::Reservations, key_type: &str) -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or_else(|| Error::refused("no HOME for the default key path; use -f"))?;
    let mut home = home.into_vec();
    let leaf: &str = match key_type {
        "mldsa87-p384" => ".ssh/id_mldsa87_p384",
        "mldsa87-ed448" => ".ssh/id_mldsa87_ed448",
        _ => ".ssh/id_ed25519",
    };
    td_alloc::reserve_vec(admission, &mut home, leaf.len() + 1)?;
    if !home.ends_with(b"/") {
        td_alloc::push_in(admission, &mut home, b'/')?;
    }
    td_alloc::extend_from_slice_in(admission, &mut home, leaf.as_bytes())?;
    Ok(PathBuf::from(OsString::from_vec(home)))
}

/// A key at the default path has `~/.ssh` made for it, private, as OpenSSH does.
/// A path the caller named is theirs to have prepared. The directory, if made.
fn create_default_directory(path: &Path) -> Result<Option<&Path>> {
    let Some(directory) = path.parent() else {
        return Ok(None);
    };
    match fs::DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => Ok(Some(directory)),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn default_comment(admission: &impl td_alloc::Reservations) -> Result<String> {
    let mut user = std::env::var("USER").unwrap_or_default();
    let mut bytes = Vec::new();
    if let Ok(mut file) = File::open("/etc/hostname") {
        let mut chunk = [0; 256];
        loop {
            match file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => td_alloc::extend_from_slice_in(
                    admission,
                    &mut bytes,
                    chunk.get(..n).ok_or(td_alloc::Error)?,
                )?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    bytes.clear();
                    break;
                }
            }
        }
    }
    let host = std::str::from_utf8(&bytes).unwrap_or_default().trim();
    td_alloc::reserve_string_in(admission, &mut user, 1 + host.len())?;
    td_alloc::push_str_in(admission, &mut user, "@")?;
    td_alloc::push_str_in(admission, &mut user, host)?;
    Ok(user)
}

fn path_suffix_in(
    admission: &impl td_alloc::Reservations,
    path: &Path,
    suffix: &[u8],
) -> Result<PathBuf> {
    let name = path.as_os_str().as_bytes();
    let mut bytes = td_alloc::with_capacity_in(admission, name.len().saturating_add(suffix.len()))?;
    td_alloc::extend_from_slice_in(admission, &mut bytes, name)?;
    td_alloc::extend_from_slice_in(admission, &mut bytes, suffix)?;
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

fn load_private(
    admission: &td_alloc::Alloc,
    path: &Path,
    passphrase: Option<&str>,
    batch_prompt: bool,
) -> Result<PrivateKey> {
    let mut input = File::open(path)
        .map_err(|e| Error::refused_in(admission, format_args!("{}: {e}", path.display())))?;
    let file = PrivateKeyFile::read_file(admission, &mut input)?;
    if !file.is_encrypted() {
        return file.decrypt(admission, None);
    }
    if let Some(passphrase) = passphrase {
        return file.decrypt(admission, Some(passphrase.as_bytes()));
    }
    let prompt = td_alloc::format_in(
        admission,
        format_args!("Enter passphrase for \"{}\": ", path.display()),
    )
    .map_err(|_| td_alloc::Error)?;
    let mut answer = Prompter::new(batch_prompt).secret(&prompt)?;
    let key = file.decrypt(admission, Some(&answer));
    td_primitives::ct::zero(&mut answer);
    key
}

fn print_public(admission: &td_alloc::Alloc, arguments: &Arguments) -> Result<i32> {
    let key = load_private(
        admission,
        required_file(arguments)?,
        arguments.old_passphrase.as_deref(),
        false,
    )?;
    let public = key.public();
    primary_output(&public.line_for_blob(admission, &public.key.blob_in(admission)?)?)?;
    Ok(0)
}

/// Fingerprints a public line, or a private file's cleartext public half.
fn fingerprint(admission: &td_alloc::Alloc, arguments: &Arguments) -> Result<i32> {
    if let Some(hash) = arguments.hash_name.as_deref() {
        if hash != "sha256" {
            return Err(Error::refused_in(
                admission,
                format_args!("td-ssh-keygen only prints sha256 fingerprints, not {hash}"),
            ));
        }
    }
    let path = required_file(arguments)?;
    let text = read_bounded(admission, path)?;
    let key = public_half(admission, &text, path);
    wipe_text(text);
    let key = key?;
    primary_output(&fingerprint_line(admission, &key)?)?;
    Ok(0)
}

/// A key file's comment came from whoever made the file, so it goes through the
/// filter on its way to a terminal.
fn fingerprint_line(admission: &td_alloc::Alloc, key: &PublicKey) -> Result<String> {
    let comment = if key.comment.is_empty() {
        "no comment"
    } else {
        &key.comment
    };
    let (bits, name) = match key.key {
        Material::Ed25519(_) => (256, "ED25519"),
        Material::Composite(_) => (640, "MLDSA87-P384"),
        Material::CompositeEd448(_) => (704, "MLDSA87-ED448"),
    };
    let blob = key.key.blob_in(admission)?;
    Ok(td_alloc::format_in(
        admission,
        format_args!(
            "{bits} {} {} ({name})\n",
            crate::keyfile::fingerprint(&blob),
            single_line(comment)
        ),
    )
    .map_err(|_| td_alloc::Error)?)
}

fn public_half(admission: &td_alloc::Alloc, text: &str, path: &Path) -> Result<PublicKey> {
    match PublicKey::parse_line(admission, text.lines().next().unwrap_or_default()) {
        Ok(key) => return Ok(key),
        Err(Error::Refused(_)) => {}
        Err(error) => return Err(error),
    }
    let file = PrivateKeyFile::parse(admission, text).map_err(|error| match error {
        Error::Io(e) if e.kind() == io::ErrorKind::OutOfMemory => Error::Io(e),
        _ => Error::refused_in(
            admission,
            format_args!("{} is not a key file.", path.display()),
        ),
    })?;
    if !file.is_encrypted() {
        return Ok(file.decrypt(admission, None)?.public);
    }
    Ok(file.into_public())
}

/// The bytes an SSHSIG signature covers (PROTOCOL.sshsig).
fn signed_blob(
    admission: &td_alloc::Alloc,
    namespace: &str,
    message_hash: &[u8; 64],
) -> Result<Vec<u8>> {
    let capacity = namespace
        .len()
        .saturating_add(SIG_MAGIC.len() + 4 * 4 + SIG_HASH.len() + 64);
    let mut writer = Writer::reserved_in(admission, capacity)?;
    writer.raw(SIG_MAGIC);
    writer.str(namespace).str("").str(SIG_HASH);
    writer.string(message_hash);
    Ok(writer.into_vec())
}

pub fn sign_message(
    admission: &td_alloc::Alloc,
    key: &PrivateKey,
    namespace: &str,
    message: &[u8],
) -> Result<String> {
    sign_digest(admission, key, namespace, &Sha512::digest(message))
}

fn sign_digest(
    admission: &td_alloc::Alloc,
    key: &PrivateKey,
    namespace: &str,
    hash: &[u8; 64],
) -> Result<String> {
    let signed = signed_blob(admission, namespace, hash)?;
    let signature = key.sign_blob_in(admission, &signed)?;
    let public = key.public().key.blob_in(admission)?;
    let capacity = (SIG_MAGIC.len() + 6 * 4 + SIG_HASH.len())
        .saturating_add(public.len())
        .saturating_add(namespace.len())
        .saturating_add(signature.len());
    let mut blob = Writer::reserved_in(admission, capacity)?;
    blob.raw(SIG_MAGIC);
    blob.u32(SIG_VERSION);
    blob.string(&public);
    blob.str(namespace).str("").str(SIG_HASH);
    blob.string(&signature);
    crate::keyfile::armor(admission, SIG_BEGIN, SIG_END, blob.as_slice())
}

fn message_digest(mut input: impl Read) -> io::Result<[u8; 64]> {
    let mut hash = Sha512::new();
    let mut buffer = [0; 8192];
    loop {
        match input.read(&mut buffer) {
            Ok(0) => return Ok(hash.finalize()),
            Ok(n) => hash.update(buffer.get(..n).ok_or(io::ErrorKind::InvalidData)?),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Verifies armored SSHSIG text and returns the signer's key.
pub fn verify_signature(
    admission: &td_alloc::Alloc,
    armored: &str,
    namespace: &str,
    message: &[u8],
) -> Result<Material> {
    verify_digest(admission, armored, namespace, &Sha512::digest(message))
}

fn verify_digest(
    admission: &td_alloc::Alloc,
    armored: &str,
    namespace: &str,
    hash: &[u8; 64],
) -> Result<Material> {
    let invalid = || Error::refused("Signature verification failed: invalid format");
    let mut lines = armored.lines().map(str::trim);
    if lines.next() != Some(SIG_BEGIN) {
        return Err(invalid());
    }
    let mut encoded = td_alloc::with_capacity_in(admission, armored.len())?;
    let mut closed = false;
    for line in lines {
        if line == SIG_END {
            closed = true;
            break;
        }
        td_alloc::extend_from_slice_in(admission, &mut encoded, line.as_bytes())?;
    }
    if !closed {
        return Err(invalid());
    }
    let mut blob = td_alloc::filled_vec(admission, encoded.len() / 4 * 3, 0)?;
    let n = td_encoding::from_base64_into(&encoded, &mut blob).ok_or_else(invalid)?;
    drop(encoded);
    let rest = blob
        .get(..n)
        .and_then(|data| data.strip_prefix(SIG_MAGIC))
        .ok_or_else(invalid)?;
    let mut reader = Reader::new(rest);
    if reader.u32().map_err(|_| invalid())? != SIG_VERSION {
        return Err(invalid());
    }
    let public_blob = reader.string().map_err(|_| invalid())?;
    let stated_namespace = reader.str().map_err(|_| invalid())?;
    let reserved = reader.string().map_err(|_| invalid())?;
    let hash_name = reader.str().map_err(|_| invalid())?;
    let signature_blob = reader.string().map_err(|_| invalid())?;
    reader.finish().map_err(|_| invalid())?;
    if stated_namespace != namespace {
        return Err(Error::refused_in(admission, format_args!(
            "Signature verification failed: namespace mismatch: signature made with \"{stated_namespace}\", not \"{namespace}\""
        )));
    }
    if !reserved.is_empty() || hash_name != SIG_HASH {
        return Err(Error::refused_in(
            admission,
            format_args!("Signature verification failed: unsupported hash {hash_name}"),
        ));
    }
    let public = Material::parse_in(admission, public_blob).map_err(|error| match error {
        Error::Protocol(_) => Error::refused("Signature verification failed: invalid public key"),
        other => other,
    })?;
    public
        .verify(&signed_blob(admission, namespace, hash)?, signature_blob)
        .map_err(|_| Error::refused("Signature verification failed: bad signature"))?;
    Ok(public)
}

/// `principal[,principal] ALGORITHM KEY [comment]` lines: no options.
pub fn signer_allowed(
    admission: &td_alloc::Alloc,
    allowed: &str,
    identity: &str,
    key: &Material,
) -> Result<bool> {
    for line in allowed.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((principals, public_line)) = line.split_once([' ', '\t']) else {
            continue;
        };
        let names_identity = principals.split(',').any(|name| name == identity);
        if names_identity {
            match PublicKey::line_key(admission, public_line) {
                Ok((public, _)) if public == *key => return Ok(true),
                Ok(_) | Err(Error::Refused(_)) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(false)
}

// Bounded ASCII paths for procfs descriptors and private staging names.
fn small_path<'a>(bytes: &'a mut [u8], args: std::fmt::Arguments<'_>) -> io::Result<&'a Path> {
    let mut cursor = io::Cursor::new(&mut *bytes);
    cursor.write_fmt(args)?;
    let len = cursor.position() as usize;
    let bytes = bytes.get(..len).ok_or(io::ErrorKind::InvalidInput)?;
    Ok(Path::new(OsStr::from_bytes(bytes)))
}

fn publish_signature(
    admission: &td_alloc::Alloc,
    out: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<()> {
    use std::hash::BuildHasher;
    use std::os::fd::AsRawFd;
    // Keep both parents pinned across staging, cleanup, and publication.
    const DIRECTORY_NOFOLLOW: i32 = 0o200000 | 0o400000;
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = out
        .file_name()
        .ok_or(io::ErrorKind::InvalidInput)
        .map_err(io::Error::from)?;
    let directory = File::open(parent)?;
    let nonce = std::collections::hash_map::RandomState::new().hash_one(out);
    let mut name_buf = [0; 80];
    let stage = small_path(
        &mut name_buf,
        format_args!(
            "/proc/self/fd/{}/.td-ssh-sign-{nonce:016x}",
            directory.as_raw_fd()
        ),
    )?;
    fs::DirBuilder::new().mode(0o700).create(stage)?;
    let result = (|| -> Result<()> {
        let staging = File::options()
            .read(true)
            .custom_flags(DIRECTORY_NOFOLLOW)
            .open(stage)?;
        let mut stage_buf = [0; 64];
        let child = small_path(
            &mut stage_buf,
            format_args!("/proc/self/fd/{}/signature", staging.as_raw_fd()),
        )?;
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(child)?;
        let result = write(&mut file)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                td_fs::rename_entry(&staging, OsStr::new("signature"), &directory, name)
            });
        if result.is_err() {
            let _ = fs::remove_file(child);
        }
        result?;
        Ok(())
    })();
    // Only an empty directory can be removed. Never traverse a replaced name.
    let cleanup = fs::remove_dir(stage);
    result.map_err(|error| {
        Error::refused_in(admission, format_args!("{}: {error}", out.display()))
    })?;
    directory.sync_all()?;
    cleanup?;
    Ok(())
}

fn sign_command(admission: &td_alloc::Alloc, arguments: &Arguments) -> Result<i32> {
    let namespace = arguments
        .namespace
        .as_deref()
        .ok_or_else(|| Error::refused(USAGE))?;
    let key = load_private(admission, required_file(arguments)?, None, false)?;
    match arguments.positional.as_slice() {
        [] => {
            let hash = message_digest(io::stdin().lock())?;
            primary_output(&sign_digest(admission, &key, namespace, &hash)?)?;
        }
        files => {
            for name in files {
                let hash = File::open(name).and_then(message_digest).map_err(|error| {
                    Error::refused_in(admission, format_args!("{}: {error}", name.display()))
                })?;
                let armored = sign_digest(admission, &key, namespace, &hash)?;
                let out = path_suffix_in(admission, name, b".sig")?;
                let notice = (!arguments.quiet)
                    .then(|| {
                        td_alloc::format_in(
                            admission,
                            format_args!("Write signature to {}", out.display()),
                        )
                    })
                    .transpose()
                    .map_err(|_| td_alloc::Error)?;
                publish_signature(admission, &out, |file| file.write_all(armored.as_bytes()))?;
                if let Some(text) = notice {
                    diagnostic(&text);
                }
            }
        }
    }
    Ok(0)
}

fn verify_command(
    admission: &td_alloc::Alloc,
    arguments: &Arguments,
    message: impl Read,
) -> Result<i32> {
    let namespace = arguments
        .namespace
        .as_deref()
        .ok_or_else(|| Error::refused(USAGE))?;
    let identity = arguments
        .identity
        .as_deref()
        .ok_or_else(|| Error::refused(USAGE))?;
    let signature_path = arguments
        .signature
        .as_deref()
        .ok_or_else(|| Error::refused(USAGE))?;
    let allowed = read_bounded(admission, required_file(arguments)?)?;
    let armored = read_bounded(admission, signature_path)?;
    let hash = message_digest(message)?;
    let key = verify_digest(admission, &armored, namespace, &hash)?;
    if !signer_allowed(admission, &allowed, identity, &key)? {
        return Err(Error::refused_in(
            admission,
            format_args!(
                "Could not verify signature: {identity} is not an allowed signer for this key"
            ),
        ));
    }
    if !arguments.quiet {
        let text = td_alloc::format_in(
            admission,
            format_args!("Good \"{namespace}\" signature for {identity}\n"),
        )
        .map_err(|_| td_alloc::Error)?;
        primary_output(&text)?;
    }
    Ok(0)
}

pub fn run(args: &[OsString]) -> Result<i32> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let arguments = parse(args)?;
    let reading_public = arguments.print_public
        && arguments.sign_action.is_none()
        && !arguments.fingerprint
        && arguments.generate_type.is_none();
    if arguments.old_passphrase.is_some() && !reading_public {
        return Err(Error::refused("-P is only for -y"));
    }
    if let Some(action) = arguments.sign_action.as_deref() {
        return match action {
            "sign" => sign_command(&admission, &arguments),
            "verify" => verify_command(&admission, &arguments, io::stdin().lock()),
            other => Err(Error::refused(format!(
                "-Y {other} is not supported by td-ssh-keygen"
            ))),
        };
    }
    if arguments.print_public {
        return print_public(&admission, &arguments);
    }
    if arguments.fingerprint {
        return fingerprint(&admission, &arguments);
    }
    if arguments.generate_type.is_some() || arguments.new_passphrase.is_some() {
        return generate(&admission, &arguments);
    }
    Err(Error::refused(USAGE))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    fn signer_allowed(allowed: &str, identity: &str, key: &Material) -> bool {
        td_alloc::with_reservation_limit(0, || {
            super::signer_allowed(&UNLIMITED, allowed, identity, key)
        })
        .unwrap()
    }
    use td_encoding::base64;
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use crate::kex::{ed25519_public_blob, HOST_KEY_ALGORITHM};
    use std::os::unix::ffi::OsStringExt;

    fn public_path_of(path: &Path) -> PathBuf {
        path_suffix_in(&UNLIMITED, path, b".pub").unwrap()
    }

    fn os_args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_failed_signature_can_be_retried_and_never_removes_a_competing_signature() {
        let dir = td_fs::TempDir::new("signature-stage").unwrap();
        let out = dir.path().join("note.sig");
        for concurrent in [false, true] {
            assert!(publish_signature(&UNLIMITED, &out, |stage| {
                stage.write_all(b"partial")?;
                if concurrent {
                    fs::write(&out, b"other signer")?;
                }
                Err(io::Error::from_raw_os_error(28))
            })
            .is_err());
            if concurrent {
                assert_eq!(fs::read(&out).unwrap(), b"other signer");
                assert!(
                    publish_signature(&UNLIMITED, &out, |stage| stage.write_all(b"retry")).is_err()
                );
            } else {
                assert!(!out.exists());
                publish_signature(&UNLIMITED, &out, |stage| stage.write_all(b"retry")).unwrap();
                assert_eq!(fs::read(&out).unwrap(), b"retry");
                fs::remove_file(&out).unwrap();
            }
        }
    }

    #[test]
    fn openssh_composite_key_and_sshsig() {
        const MESSAGE: &[u8] = b"This is a test, this is only a test";
        let file =
            PrivateKeyFile::parse(&UNLIMITED, include_str!("../tests/fixtures/mldsa87-p384"))
                .unwrap();
        let key = file.decrypt(&UNLIMITED, None).unwrap();
        let upstream = include_str!("../tests/fixtures/mldsa87-p384.sig");
        assert_eq!(
            verify_signature(&UNLIMITED, upstream, "unittest", MESSAGE).unwrap(),
            key.public().key
        );
        // Both components must authenticate the same bytes, independently.
        let signed_blob = key.sign_blob_in(&UNLIMITED, MESSAGE).unwrap();
        let mut wire = Reader::new(&signed_blob);
        assert_eq!(wire.str().unwrap(), crate::signature::HYBRID);
        let offset = signed_blob.len() - wire.string().unwrap().len();
        for index in [offset, signed_blob.len() - 1] {
            let mut altered = signed_blob.clone();
            *altered.get_mut(index).unwrap() ^= 1;
            assert!(key.public().key.verify(MESSAGE, &altered).is_err());
        }
        let signed = sign_message(&UNLIMITED, &key, "unittest", MESSAGE).unwrap();
        assert_eq!(
            verify_signature(&UNLIMITED, &signed, "unittest", MESSAGE).unwrap(),
            key.public().key
        );
        assert!(verify_signature(&UNLIMITED, &signed, "unittest", b"other").is_err());
    }

    #[test]
    fn streaming_signature_files_charge_the_whole_command_before_publication() {
        let dir = td_fs::TempDir::new("ssh-signed-files").unwrap();
        let key = dir.join("key");
        let message = dir.join("message");
        let out = dir.join("message.sig");
        let allowed = dir.join("allowed");
        let source = include_str!("../tests/fixtures/mldsa87-p384");
        fs::write(&key, source).unwrap();
        let public = PrivateKeyFile::parse(&UNLIMITED, source)
            .unwrap()
            .decrypt(&UNLIMITED, None)
            .unwrap()
            .public;
        fs::write(
            &allowed,
            format!("alice {}", public.to_line(&UNLIMITED).unwrap()),
        )
        .unwrap();
        let content = [0x5au8; 8193];
        fs::write(&message, content).unwrap();
        let args = Arguments {
            file: Some(key),
            namespace: Some("git".into()),
            positional: vec![message],
            quiet: true,
            ..Default::default()
        };
        let mut signed = false;
        for limit in 0..64 {
            let result = td_alloc::with_reservation_limit(0, || {
                sign_command(&td_alloc::Alloc::new(limit), &args)
            });
            if result.is_ok() {
                signed = true;
                break;
            }
            assert!(matches!(result, Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory));
            assert!(!out.exists());
        }
        assert!(signed);
        let args = Arguments {
            file: Some(allowed),
            signature: Some(out),
            identity: Some("alice".into()),
            ..args
        };
        let mut verified = false;
        for limit in 0..32 {
            let result = td_alloc::with_reservation_limit(0, || {
                verify_command(&td_alloc::Alloc::new(limit), &args, content.as_slice())
            });
            if result.is_ok() {
                assert!(limit > 0);
                verified = true;
                break;
            }
            assert!(matches!(result, Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory));
        }
        assert!(verified);
    }

    #[test]
    fn signatures_verify_and_bind_namespace_message_and_key() {
        let key = PrivateKey::from_seed_in(&UNLIMITED, &[11; 32], "").unwrap();
        let armored =
            td_alloc::with_reservation_limit(0, || sign_message(&UNLIMITED, &key, "git", b"hello"))
                .unwrap();
        assert_eq!(
            verify_signature(&UNLIMITED, &armored, "git", b"hello").unwrap(),
            key.public().key
        );
        assert!(
            matches!(verify_signature(&td_alloc::Alloc::new(2), &armored, "file", b"hello"), Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory)
        );
        assert!(
            matches!(verify_signature(&UNLIMITED, &armored, "file", b"hello"), Err(Error::Refused(reason)) if reason.contains("namespace mismatch"))
        );
        assert!(verify_signature(&UNLIMITED, &armored, "git", b"other").is_err());
        assert!(verify_signature(&UNLIMITED, "nonsense", "git", b"hello").is_err());
        let mut signed = false;
        let mut verified = false;
        for limit in 0..=8 {
            td_alloc::with_reservation_limit(0, || {
                match sign_message(&td_alloc::Alloc::new(limit), &key, "git", b"hello") {
                    Ok(text) => {
                        assert_eq!(text, armored);
                        signed = true;
                    }
                    Err(error) => assert!(
                        !signed
                            && matches!(error, Error::Io(ref e) if e.kind() == io::ErrorKind::OutOfMemory),
                        "{error}"
                    ),
                }
                match verify_signature(&td_alloc::Alloc::new(limit), &armored, "git", b"hello") {
                    Ok(public) => {
                        assert_eq!(public, key.public().key);
                        verified = true;
                    }
                    Err(error) => assert!(
                        !verified
                            && matches!(error, Error::Io(ref e) if e.kind() == io::ErrorKind::OutOfMemory),
                        "{error}"
                    ),
                }
            });
            if limit == 0 {
                assert!(!signed && !verified);
            }
        }
        assert!(signed && verified);
        let content = vec![0x5a; 16_385];
        assert_eq!(
            message_digest(content.as_slice()).unwrap(),
            Sha512::digest(&content)
        );
        let tampered = armored.replacen('A', "B", 1);
        assert!(verify_signature(&UNLIMITED, &tampered, "git", b"hello").is_err());
    }

    #[test]
    fn allowed_signers_require_the_identity_and_the_key_together() {
        let key = PrivateKey::from_seed_in(&UNLIMITED, &[12; 32], "")
            .unwrap()
            .public;
        let other = PrivateKey::from_seed_in(&UNLIMITED, &[13; 32], "")
            .unwrap()
            .public;
        let allowed = format!(
            "# comment\n\nalice,bob {}",
            key.to_line(&UNLIMITED).unwrap()
        );
        assert!(signer_allowed(&allowed, "alice", &key.key));
        assert!(signer_allowed(&allowed, "bob", &key.key));
        assert!(!signer_allowed(&allowed, "carol", &key.key));
        assert!(!signer_allowed(&allowed, "alice", &other.key));
        // An option is not a form this reads: the line admits no one.
        let with_option = format!(
            "alice namespaces=\"git\" {}",
            key.to_line(&UNLIMITED).unwrap()
        );
        assert!(!signer_allowed(&with_option, "alice", &key.key));
    }

    #[test]
    fn a_small_order_key_is_no_signer_and_verifies_nothing() {
        let mut identity = [0u8; 32];
        identity[0] = 1;
        let blob = ed25519_public_blob(&identity);
        let allowed = format!("alice {HOST_KEY_ALGORITHM} {}\n", base64(&blob));
        assert!(!signer_allowed(
            &allowed,
            "alice",
            &Material::Ed25519(identity)
        ));

        // The universal signature, over any message at all.
        let mut universal = [0u8; 64];
        universal[0] = 1;
        let mut signature_blob = Writer::new();
        signature_blob.str(HOST_KEY_ALGORITHM).string(&universal);
        let mut armored_blob = Writer::new();
        armored_blob.raw(SIG_MAGIC);
        armored_blob.u32(SIG_VERSION);
        armored_blob.string(&blob);
        armored_blob.str("git").str("").str(SIG_HASH);
        armored_blob.string(signature_blob.as_slice());
        let armored =
            crate::keyfile::armor(&UNLIMITED, SIG_BEGIN, SIG_END, armored_blob.as_slice()).unwrap();
        let error = verify_signature(&UNLIMITED, &armored, "git", b"anything")
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("invalid public key"), "{error}");
    }

    #[test]
    fn arguments_parse_in_the_forms_callers_use() {
        let args = os_args(&["-q", "-t", "ed25519", "-N", "", "-C", "c", "-f", "k"]);
        let parsed = parse(&args).unwrap();
        assert!(parsed.quiet);
        assert_eq!(parsed.generate_type.as_deref(), Some("ed25519"));
        assert_eq!(parsed.new_passphrase.as_deref(), Some(""));
        assert_eq!(parsed.file, Some(PathBuf::from("k")));
        assert!(parse(&os_args(&["-Z"])).is_err());
    }

    #[test]
    fn a_path_keeps_its_bytes_and_only_a_path_may_be_other_than_text() {
        let name = OsString::from_vec(b"k\xff".to_vec());
        let attached = OsString::from_vec(b"-fk\xff".to_vec());
        let path = Some(PathBuf::from(&name));
        for args in [
            vec![OsString::from("-f"), name.clone()],
            vec![attached.clone()],
        ] {
            assert_eq!(parse(&args).unwrap().file, path);
        }
        let parsed = parse(&[OsString::from("-s"), name.clone(), name.clone()]).unwrap();
        assert_eq!(parsed.signature, path);
        assert_eq!(parsed.positional, [PathBuf::from(&name)]);
        for flag in ["-t", "-N", "-P", "-C", "-E", "-Y", "-n", "-I"] {
            let error = parse(&[OsString::from(flag), name.clone()])
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains("not UTF-8"), "{flag}: {error}");
        }
        let error = parse(&[OsString::from_vec(b"-\xff".to_vec())])
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains(r"unknown option -- \xff"), "{error}");
    }

    #[test]
    fn a_key_at_a_path_that_is_not_text_is_written_there() {
        let dir = td_fs::TempDir::new("td-ssh-keygen").unwrap();
        let mut name = dir.path().as_os_str().as_bytes().to_vec();
        name.extend_from_slice(b"/k\xff");
        let path = PathBuf::from(OsString::from_vec(name));
        assert_eq!(run(&generate_args(&path)).unwrap(), 0);
        assert!(PrivateKeyFile::parse(&UNLIMITED, &fs::read_to_string(&path).unwrap()).is_ok());
        assert!(fs::symlink_metadata(public_path_of(&path)).is_ok());
    }

    /// Asked for a protected key, or not saying which, leaves nothing behind.
    #[test]
    fn only_an_unprotected_key_is_written_and_only_when_asked_for_by_name() {
        let dir = td_fs::TempDir::new("td-ssh-keygen").unwrap();
        let path = dir.path().join("k");
        let path_arg = path.clone().into_os_string();
        for flags in [
            &["-q", "-t", "ed25519", "-N", "x", "-f"][..],
            &["-q", "-t", "ed25519", "-f"],
        ] {
            let mut args = os_args(flags);
            args.push(path_arg.clone());
            let error = run(&args).err().unwrap().to_string();
            assert!(error.contains("only unprotected keys"), "{error}");
            assert!(fs::symlink_metadata(&path).is_err());
        }
        let mut args = os_args(&["-q", "-t", "ed25519", "-N", "", "-P", "", "-f"]);
        args.push(path_arg);
        let error = run(&args).err().unwrap().to_string();
        assert!(error.contains("only for -y"), "{error}");
        assert!(fs::symlink_metadata(&path).is_err());
        for flags in [
            &["-q", "-Y", "sign", "-P", "x", "-n", "n", "-f", "k"][..],
            &["-l", "-P", "x", "-f", "k"],
            &["-y", "-Y", "sign", "-P", "x", "-n", "n", "-f", "k"],
        ] {
            let error = run(&os_args(flags)).err().unwrap().to_string();
            assert!(error.contains("only for -y"), "{flags:?}: {error}");
        }
    }

    #[test]
    fn generation_refuses_other_types_and_an_existing_file() {
        let dir = td_fs::TempDir::new("td-ssh-keygen").unwrap();
        let path = dir.path().join("k");
        let base = |extra: &[&str]| -> Vec<OsString> {
            let mut args = os_args(&["-q", "-N", "", "-C", "c", "-f"]);
            args.push(path.clone().into_os_string());
            args.extend(os_args(extra));
            args
        };
        assert!(run(&base(&["-t", "rsa"])).is_err());
        assert_eq!(run(&base(&["-t", "ed25519"])).unwrap(), 0);
        assert!(run(&base(&["-t", "ed25519"])).is_err());
        let text = fs::read_to_string(&path).unwrap();
        assert!(PrivateKeyFile::parse(&UNLIMITED, &text).is_ok());
        let public = fs::read_to_string(public_path_of(&path)).unwrap();
        assert_eq!(
            PublicKey::parse_line(&UNLIMITED, &public).unwrap().comment,
            "c"
        );
        let hostile =
            PublicKey::parse_line(&UNLIMITED, &format!("{} a\x1b[2Jb", public.trim())).unwrap();
        assert!(
            matches!(fingerprint_line(&td_alloc::Alloc::new(0), &hostile), Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory)
        );
        let line =
            td_alloc::with_reservation_limit(0, || fingerprint_line(&UNLIMITED, &hostile)).unwrap();
        assert!(!line.contains('\x1b'), "{line:?}");
        assert!(line.contains("a?[2Jb"), "{line:?}");
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    }

    fn generate_args(path: &Path) -> Vec<OsString> {
        let mut args = os_args(&["-q", "-t", "ed25519", "-N", "", "-f"]);
        args.push(path.as_os_str().to_os_string());
        args
    }

    #[test]
    #[allow(clippy::panic)]
    fn a_key_pair_is_fully_admitted_before_either_file_is_created() {
        let dir = td_fs::TempDir::new("ssh-key-pair-allowance").unwrap();
        for kind in ["ed25519", "mldsa87-p384", "mldsa87-ed448"] {
            let path = dir.join(kind);
            let public = public_path_of(&path);
            let mut args = parse(&generate_args(&path)).unwrap();
            args.generate_type = Some(kind.into());
            args.quiet = kind != "ed25519";
            args.comment = Some("admission test".into());
            let mut complete = false;
            for attempts in 0..32 {
                let result = td_alloc::with_reservation_limit(0, || {
                    generate(&td_alloc::Alloc::new(attempts), &args)
                });
                match result {
                    Ok(0) => {
                        assert!(attempts > 0);
                        let decoded = PublicKey::parse_line(
                            &UNLIMITED,
                            &fs::read_to_string(&public).unwrap(),
                        )
                        .unwrap();
                        let secret =
                            PrivateKeyFile::parse_owned(&UNLIMITED, fs::read(&path).unwrap())
                                .unwrap();
                        assert_eq!(secret.public(), &decoded.key);
                        assert_eq!(decoded.comment, "admission test");
                        complete = true;
                        break;
                    }
                    Err(Error::Io(error)) if error.kind() == io::ErrorKind::OutOfMemory => {
                        assert!(!path.exists());
                        assert!(!public.exists());
                    }
                    other => panic!("unexpected key generation result {other:?}"),
                }
            }
            assert!(complete, "{kind}");
        }
    }

    #[test]
    fn an_existing_public_half_leaves_no_new_private_key() {
        let dir = td_fs::TempDir::new("td-ssh-keygen").unwrap();
        let path = dir.path().join("k");
        let public = public_path_of(&path);
        fs::write(&public, "keep me\n").unwrap();
        let error = run(&generate_args(&path)).err().unwrap().to_string();
        assert!(error.contains("already exists"), "{error}");
        assert!(fs::symlink_metadata(&path).is_err());
        assert_eq!(fs::read_to_string(&public).unwrap(), "keep me\n");
    }

    #[test]
    fn an_existing_private_key_is_kept_with_no_public_half_made() {
        let dir = td_fs::TempDir::new("td-ssh-keygen").unwrap();
        let path = dir.path().join("k");
        fs::write(&path, "keep me\n").unwrap();
        assert!(run(&generate_args(&path)).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep me\n");
        assert!(fs::symlink_metadata(public_path_of(&path)).is_err());
    }

    #[test]
    fn a_public_half_that_cannot_be_written_takes_the_private_key_with_it() {
        let dir = td_fs::TempDir::new("td-ssh-keygen").unwrap();
        let path = dir.path().join("k");
        let unwritable = dir.path().join("absent/k.pub");
        assert!(write_pair(&path, "private", &unwritable, "public").is_err());
        assert!(fs::symlink_metadata(&path).is_err());
        let public = dir.path().join("k.pub");
        write_pair(&path, "private", &public, "public").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "private");
        assert_eq!(fs::read_to_string(&public).unwrap(), "public");
    }
}
