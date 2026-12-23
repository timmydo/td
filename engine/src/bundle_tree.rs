//! The service bundle tree check (SERVICES.md, "Building a bundle"): what a
//! bundle recipe's last step holds its output to, `td-builder bundle` the
//! tree it exports, and td-admin's installer the tree it unpacked. The
//! manifest, provenance and static-PIE rules are `service_bundle`'s; the
//! walk, the companion pairing and the state schema are here. Matching a
//! companion to its program is the caller's: a builder checks the ELF pair
//! whole.
//!
//! td-update mounts this file by path. A crate that does also mounts
//! `allocation`, `nar` and `service_bundle` at its root, and under
//! `cfg(test)` names td-fs's `temp_dir` as `test_temp`.

use crate::allocation::{self, Alloc};
use crate::nar::{O_NOFOLLOW, O_NONBLOCK};
use crate::service_bundle as bundle;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Which tree is checked: a bundle recipe's output, which holds no
/// provenance, or the tree `td-builder bundle` exports, which must.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    Recipe,
    Export,
}

/// What the tree must be: the service its manifest names, and the share
/// file, if any, whose td-db schema version is the manifest's
/// `state-version`.
#[derive(Clone, Copy, Debug)]
pub struct Expect<'a> {
    pub service: &'a str,
    pub state_schema: Option<&'a str>,
}

/// The deepest directory below `share/`.
pub const MAX_SHARE_DEPTH: usize = 16;

/// The largest program in `bin/`. It is read whole, by an installer running
/// as root too, and its symbols are in its companion.
pub const MAX_PROGRAM: u64 = 128 << 20;

type Result<T> = std::result::Result<T, String>;

pub fn text(admission: &Alloc, args: fmt::Arguments<'_>) -> String {
    allocation::format_in(admission, args).unwrap_or_default()
}

/// A load-bearing string: a refused reservation is an error, not "".
pub fn owned(admission: &Alloc, args: fmt::Arguments<'_>) -> Result<String> {
    allocation::format_in(admission, args)
        .map_err(|_| text(admission, format_args!("allocation refused")))
}

pub fn at(admission: &Alloc, base: &Path, name: &str) -> Result<PathBuf> {
    // An empty base would make `/NAME`.
    if base.as_os_str().is_empty() {
        return Err(text(
            admission,
            format_args!("an empty path cannot hold {name}"),
        ));
    }
    let refused = |_| text(admission, format_args!("path allocation refused"));
    let base = base.as_os_str().as_bytes();
    let len = base.len().saturating_add(name.len()).saturating_add(1);
    let mut bytes = allocation::with_capacity_in(admission, len).map_err(refused)?;
    for part in [base, b"/", name.as_bytes()] {
        allocation::extend_from_slice_in(admission, &mut bytes, part).map_err(refused)?;
    }
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Directory,
    File { executable: bool, len: u64 },
}

/// A directory or a regular file; a bundle holds nothing else.
fn kind(admission: &Alloc, path: &Path, name: &str) -> Result<Kind> {
    let meta =
        fs::symlink_metadata(path).map_err(|e| text(admission, format_args!("{name}: {e}")))?;
    if meta.is_dir() {
        Ok(Kind::Directory)
    } else if meta.is_file() {
        Ok(Kind::File {
            executable: meta.permissions().mode() & 0o111 != 0,
            len: meta.len(),
        })
    } else {
        Err(text(
            admission,
            format_args!(
                "{name} is a symlink or special file; a bundle holds only directories and \
                 regular files"
            ),
        ))
    }
}

fn present(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// The regular file at `path`, `len` bytes when it was inspected, whole when
/// at most `limit`.
fn whole(admission: &Alloc, path: &Path, name: &str, len: u64, limit: u64) -> Result<Vec<u8>> {
    if len > limit {
        return Err(text(
            admission,
            format_args!("{name} exceeds {limit} bytes"),
        ));
    }
    let failed = |e: &dyn fmt::Display| text(admission, format_args!("read {name}: {e}"));
    let mut file = opened(admission, path, name, len)?;
    let size = usize::try_from(len).map_err(|e| failed(&e))?;
    let mut bytes = allocation::filled_vec(admission, size, 0u8).map_err(|e| failed(&e))?;
    file.read_exact(&mut bytes).map_err(|e| failed(&e))?;
    if file.read(&mut [0u8; 1]).map_err(|e| failed(&e))? != 0 {
        return Err(changed(admission, name));
    }
    Ok(bytes)
}

fn changed(admission: &Alloc, name: &str) -> String {
    text(
        admission,
        format_args!("{name} changed while it was checked"),
    )
}

/// The regular file at `path`, still the `len` bytes it was when inspected
/// by name. Neither a link nor a device put there since is opened.
fn opened(admission: &Alloc, path: &Path, name: &str, len: u64) -> Result<fs::File> {
    let failed = |e| text(admission, format_args!("open {name}: {e}"));
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
        .map_err(failed)?;
    let meta = file.metadata().map_err(failed)?;
    if !meta.is_file() || meta.len() != len {
        return Err(changed(admission, name));
    }
    Ok(file)
}

/// A regular file no one may execute, read whole when at most `limit`.
fn data(admission: &Alloc, path: &Path, name: &str, limit: u64) -> Result<Vec<u8>> {
    match kind(admission, path, name)? {
        Kind::File {
            executable: false,
            len,
        } => whole(admission, path, name, len, limit),
        Kind::File { .. } => Err(text(
            admission,
            format_args!("{name} is executable; only bin/ holds programs"),
        )),
        Kind::Directory => Err(text(
            admission,
            format_args!("{name} is a directory, not a file"),
        )),
    }
}

fn is_directory(admission: &Alloc, path: &Path, name: &str) -> Result<()> {
    if kind(admission, path, name)? != Kind::Directory {
        return Err(text(admission, format_args!("{name} is not a directory")));
    }
    Ok(())
}

fn directory(admission: &Alloc, path: &Path, name: &str) -> Result<fs::ReadDir> {
    is_directory(admission, path, name)?;
    fs::read_dir(path).map_err(|e| text(admission, format_args!("read {name}: {e}")))
}

/// The UTF-8 names in a directory, in no particular order.
fn names<'a>(
    admission: &'a Alloc,
    entries: fs::ReadDir,
    name: &'a str,
) -> impl Iterator<Item = Result<(String, PathBuf)>> + 'a {
    entries.map(move |entry| {
        let entry = entry.map_err(|e| text(admission, format_args!("read {name}: {e}")))?;
        let file = entry.file_name().into_string().map_err(|raw| {
            text(
                admission,
                format_args!(
                    "{name}/{} is not a UTF-8 name",
                    raw.as_bytes().escape_ascii()
                ),
            )
        })?;
        Ok((file, entry.path()))
    })
}

/// Hold the tree at `root` to the bundle layout and rules. `pair` is asked
/// whether a program and its companion, both present, belong together.
pub fn check(
    admission: &Alloc,
    root: &Path,
    expect: Expect<'_>,
    stage: Stage,
    pair: impl Fn(&Path, &Path) -> Result<()>,
) -> Result<()> {
    let allowed: &[&str] = match stage {
        Stage::Recipe => &[bundle::MANIFEST, bundle::PROGRAMS, "lib", bundle::SHARE],
        Stage::Export => &[
            bundle::MANIFEST,
            bundle::PROVENANCE,
            bundle::PROGRAMS,
            "lib",
            bundle::SHARE,
        ],
    };
    for entry in names(
        admission,
        directory(admission, root, "the bundle root")?,
        ".",
    ) {
        let (name, _) = entry?;
        if !allowed.contains(&name.as_str()) {
            return Err(text(
                admission,
                format_args!(
                    "{name} does not belong in a bundle {}: it holds only {}",
                    match stage {
                        Stage::Recipe => "recipe output",
                        Stage::Export => "tree",
                    },
                    Listed(allowed)
                ),
            ));
        }
    }
    for required in [bundle::MANIFEST, bundle::PROGRAMS, "lib"] {
        if !present(&at(admission, root, required)?) {
            return Err(text(
                admission,
                format_args!("the bundle has no {required}"),
            ));
        }
    }
    let manifest = data(
        admission,
        &at(admission, root, bundle::MANIFEST)?,
        bundle::MANIFEST,
        bundle::MAX_BYTES as u64,
    )?;
    let mut storage = bundle::Storage::new();
    let manifest = bundle::parse(&manifest, &mut storage)
        .map_err(|error| text(admission, format_args!("manifest: {error}")))?;
    let service = manifest.service();
    if service.name != expect.service {
        return Err(text(
            admission,
            format_args!(
                "manifest: the bundle is service {} but its manifest names {}",
                expect.service, service.name
            ),
        ));
    }
    // Companions first: every path under lib/ is then a plain directory
    // or file before the pairing opens one.
    companions(admission, root)?;
    programs(admission, root, pair)?;
    for program in manifest.programs() {
        if !present(&at(admission, root, program)?) {
            return Err(text(
                admission,
                format_args!("manifest: {program} is not in the bundle"),
            ));
        }
    }
    let share = at(admission, root, bundle::SHARE)?;
    if present(&share) {
        is_directory(admission, &share, bundle::SHARE)?;
        shared(admission, &share, bundle::SHARE, 0)?;
    }
    if let Some(schema) = expect.state_schema {
        let declared = state_schema(admission, root, schema)?;
        if declared != service.state_version {
            return Err(text(
                admission,
                format_args!(
                    "manifest: state-version={} but {schema} is schema version {declared}",
                    service.state_version
                ),
            ));
        }
    }
    if stage == Stage::Export {
        let bytes = data(
            admission,
            &at(admission, root, bundle::PROVENANCE)?,
            bundle::PROVENANCE,
            bundle::MAX_BYTES as u64,
        )?;
        let record = bundle::parse_provenance(&bytes)
            .map_err(|error| text(admission, format_args!("{error}")))?;
        if record.service != expect.service {
            return Err(text(
                admission,
                format_args!(
                    "provenance names service {} in bundle {}",
                    record.service, expect.service
                ),
            ));
        }
    }
    Ok(())
}

/// `a, b and c`.
struct Listed<'a>(&'a [&'a str]);

impl fmt::Display for Listed<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let last = self.0.len().saturating_sub(1);
        for (index, name) in self.0.iter().enumerate() {
            match index {
                0 => {}
                _ if index == last => f.write_str(" and ")?,
                _ => f.write_str(", ")?,
            }
            f.write_str(name)?;
        }
        Ok(())
    }
}

/// Every file in `bin/` is a static PIE with a build-ID-matched companion.
fn programs(
    admission: &Alloc,
    root: &Path,
    pair: impl Fn(&Path, &Path) -> Result<()>,
) -> Result<()> {
    let bin = at(admission, root, bundle::PROGRAMS)?;
    let companions = at(admission, root, bundle::COMPANIONS)?;
    for entry in names(admission, directory(admission, &bin, "bin")?, "bin") {
        let (name, path) = entry?;
        if !bundle::is_program_name(&name) {
            return Err(text(
                admission,
                format_args!("bin/{name} is not a program name"),
            ));
        }
        let shown = text(admission, format_args!("bin/{name}"));
        let Kind::File {
            executable: true,
            len,
        } = kind(admission, &path, &shown)?
        else {
            return Err(text(
                admission,
                format_args!("{shown} is not an executable regular file"),
            ));
        };
        let bytes = whole(admission, &path, &shown, len, MAX_PROGRAM)?;
        bundle::static_pie(&bytes)
            .map_err(|refusal| text(admission, format_args!("bin/{name} {refusal}")))?;
        let companion = at(
            admission,
            &companions,
            &owned(
                admission,
                format_args!("{name}{}", bundle::COMPANION_SUFFIX),
            )?,
        )?;
        if !present(&companion) {
            return Err(text(
                admission,
                format_args!(
                    "bin/{name} has no debug companion {}/{name}{}",
                    bundle::COMPANIONS,
                    bundle::COMPANION_SUFFIX
                ),
            ));
        }
        pair(&path, &companion)?;
    }
    Ok(())
}

/// `lib/` holds only `debug/`, which holds the companions and the coverage
/// marker; each companion's program is in `bin/`.
fn companions(admission: &Alloc, root: &Path) -> Result<()> {
    let lib = at(admission, root, "lib")?;
    for entry in names(admission, directory(admission, &lib, "lib")?, "lib") {
        let (name, _) = entry?;
        if name != "debug" {
            return Err(text(
                admission,
                format_args!("lib/{name} does not belong in a bundle: lib/ holds only debug/"),
            ));
        }
    }
    let debug = at(admission, &lib, "debug")?;
    for entry in names(
        admission,
        directory(admission, &debug, "lib/debug")?,
        "lib/debug",
    ) {
        let (name, path) = entry?;
        if name == bundle::ASSEMBLY_MARKER {
            let marker = data(
                admission,
                &path,
                &text(admission, format_args!("lib/debug/{name}")),
                64 * 1024,
            )?;
            if bundle::is_elf(&marker) {
                return Err(text(admission, format_args!("lib/debug/{name} is an ELF")));
            }
        } else if name != "bin" {
            return Err(text(
                admission,
                format_args!(
                    "lib/debug/{name} does not belong in a bundle: lib/debug/ holds only bin/ \
                     and {}",
                    bundle::ASSEMBLY_MARKER
                ),
            ));
        }
    }
    let companions = at(admission, root, bundle::COMPANIONS)?;
    let bin = at(admission, root, bundle::PROGRAMS)?;
    for entry in names(
        admission,
        directory(admission, &companions, bundle::COMPANIONS)?,
        bundle::COMPANIONS,
    ) {
        let (name, path) = entry?;
        let program = name
            .strip_suffix(bundle::COMPANION_SUFFIX)
            .filter(|program| bundle::is_program_name(program))
            .ok_or_else(|| {
                text(
                    admission,
                    format_args!(
                        "{}/{name} is not a companion name, PROGRAM{}",
                        bundle::COMPANIONS,
                        bundle::COMPANION_SUFFIX
                    ),
                )
            })?;
        let shown = text(admission, format_args!("{}/{name}", bundle::COMPANIONS));
        if !matches!(
            kind(admission, &path, &shown)?,
            Kind::File {
                executable: false,
                ..
            }
        ) {
            return Err(text(
                admission,
                format_args!("{shown} is not a non-executable regular file"),
            ));
        }
        if !present(&at(admission, &bin, program)?) {
            return Err(text(
                admission,
                format_args!(
                    "{}/{name} is a companion of bin/{program}, which is not in the bundle",
                    bundle::COMPANIONS
                ),
            ));
        }
    }
    Ok(())
}

/// Below `share/`, directories and data files: nothing executable, no ELF.
fn shared(admission: &Alloc, path: &Path, name: &str, depth: usize) -> Result<()> {
    match kind(admission, path, name)? {
        Kind::Directory if depth > MAX_SHARE_DEPTH => Err(text(
            admission,
            format_args!("{name} is deeper than {MAX_SHARE_DEPTH} directories below share/"),
        )),
        Kind::Directory => {
            for entry in names(admission, directory(admission, path, name)?, name) {
                let (child, child_path) = entry?;
                shared(
                    admission,
                    &child_path,
                    &text(admission, format_args!("{name}/{child}")),
                    depth.saturating_add(1),
                )?;
            }
            Ok(())
        }
        Kind::File {
            executable: true, ..
        } => Err(text(
            admission,
            format_args!("{name} is executable; only bin/ holds programs"),
        )),
        Kind::File { len, .. } => {
            let mut magic = [0u8; 4];
            if len >= 4 {
                opened(admission, path, name, len)?
                    .read_exact(&mut magic)
                    .map_err(|e| text(admission, format_args!("read {name}: {e}")))?;
            }
            if bundle::is_elf(&magic) {
                return Err(text(
                    admission,
                    format_args!("{name} is an ELF; only bin/ holds programs"),
                ));
            }
            Ok(())
        }
    }
}

/// The td-db schema version the share file `schema` declares.
fn state_schema(admission: &Alloc, root: &Path, schema: &str) -> Result<u64> {
    let inside = schema
        .strip_prefix(bundle::SHARE)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|rest| {
            !rest.is_empty() && rest.split('/').all(|part| !matches!(part, "" | "." | ".."))
        });
    if !inside {
        return Err(text(
            admission,
            format_args!("the state schema {schema} is not a file below share/"),
        ));
    }
    let bytes = data(admission, &at(admission, root, schema)?, schema, 1 << 20)?;
    bundle::schema_version(&bytes).ok_or_else(|| {
        text(
            admission,
            format_args!("{schema} does not begin `store NAME version N;`"),
        )
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;
    use crate::test_temp::TempDir;
    use std::cell::RefCell;

    /// A static PIE of one dynamic segment.
    fn pie() -> Vec<u8> {
        let mut elf = vec![0u8; 64 + 56];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[0x10] = 3;
        elf[0x12] = 62;
        elf[0x14] = 1;
        elf[0x20] = 64;
        elf[0x36] = 56;
        elf[0x38] = 1;
        elf[64] = 2;
        elf[64 + 8] = 120;
        elf[64 + 32] = 32;
        elf.extend_from_slice(&0x6fff_fffbu64.to_le_bytes());
        elf.extend_from_slice(&0x0800_0000u64.to_le_bytes());
        elf.extend_from_slice(&[0; 16]);
        elf
    }

    fn bundle_at(root: &Path) {
        for (name, bytes, mode) in [
            (
                "manifest",
                b"[service]\nname=demo\ninterface=1\nstate-version=1\n\n[account demo]\n\n\
                  [unit demo-serve]\ntype=daemon\naccount=demo\nexec=bin/demo\n"
                    .to_vec(),
                0o644,
            ),
            ("bin/demo", pie(), 0o755),
            ("lib/debug/bin/demo.debug", b"companion".to_vec(), 0o644),
        ] {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    fn checked(root: &Path, pair: impl Fn(&Path, &Path) -> Result<()>) -> Result<()> {
        check(
            &Alloc::UNLIMITED,
            root,
            Expect {
                service: "demo",
                state_schema: None,
            },
            Stage::Recipe,
            pair,
        )
    }

    #[test]
    fn the_caller_pairs_each_program_with_its_companion() {
        let dir = TempDir::new("bundle-tree").unwrap();
        bundle_at(dir.path());
        let asked = RefCell::new(Vec::new());
        checked(dir.path(), |program, companion| {
            asked
                .borrow_mut()
                .push((program.to_owned(), companion.to_owned()));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            asked.into_inner(),
            [(
                dir.path().join("bin/demo"),
                dir.path().join("lib/debug/bin/demo.debug")
            )]
        );
        assert_eq!(
            checked(dir.path(), |_, _| Err("not a pair".into())),
            Err("not a pair".into())
        );
        // A program without a companion is refused before the caller is asked.
        fs::remove_file(dir.path().join("lib/debug/bin/demo.debug")).unwrap();
        let error = checked(dir.path(), |_, _| Err("asked".into())).unwrap_err();
        assert!(error.contains("has no debug companion"), "{error}");
    }

    #[test]
    fn a_program_is_read_only_within_its_bound() {
        let dir = TempDir::new("bundle-tree-size").unwrap();
        bundle_at(dir.path());
        let program = fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join("bin/demo"))
            .unwrap();
        program.set_len(MAX_PROGRAM + 1).unwrap();
        let error = checked(dir.path(), |_, _| Ok(())).unwrap_err();
        assert_eq!(error, format!("bin/demo exceeds {MAX_PROGRAM} bytes"));
    }

    /// What a file was when inspected is what is read: not one that has
    /// grown, shrunk, or become a link since.
    #[test]
    fn a_file_that_changed_since_it_was_inspected_is_refused() {
        let dir = TempDir::new("bundle-tree-change").unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "four").unwrap();
        let read = |path: &Path, len| whole(&Alloc::UNLIMITED, path, "file", len, 16);
        assert_eq!(read(&file, 4).unwrap(), b"four");
        for len in [3, 5] {
            let error = read(&file, len).unwrap_err();
            assert!(error.contains("changed"), "{len}: {error}");
        }
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        read(&link, 4).unwrap_err();
        read(dir.path(), 4).unwrap_err();
    }

    #[test]
    fn a_refused_reservation_refuses_the_tree() {
        let dir = TempDir::new("bundle-tree-alloc").unwrap();
        bundle_at(dir.path());
        let needed = (0..500)
            .find(|attempts| {
                check(
                    &Alloc::new(*attempts),
                    dir.path(),
                    Expect {
                        service: "demo",
                        state_schema: None,
                    },
                    Stage::Recipe,
                    |_, _| Ok(()),
                )
                .is_ok()
            })
            .unwrap();
        assert!(needed > 0);
        // A name's bytes are escaped as they are written, not copied first.
        let name = std::os::unix::ffi::OsStrExt::from_bytes(b"\xff");
        fs::write(dir.path().join::<&std::ffi::OsStr>(name), "").unwrap();
        let error = names(
            &Alloc::UNLIMITED,
            fs::read_dir(dir.path()).unwrap(),
            "bundle",
        )
        .find_map(|entry| entry.err());
        assert_eq!(error.unwrap(), "bundle/\\xff is not a UTF-8 name");
        assert_eq!(
            at(&Alloc::new(1), Path::new("/a"), "b").unwrap(),
            Path::new("/a/b")
        );
    }
}
