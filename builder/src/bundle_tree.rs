//! The service bundle tree check (SERVICES.md, "Building a bundle"): what a
//! bundle recipe's last step holds its output to, and `td-builder bundle`
//! the tree it exports. The manifest, provenance and static-PIE rules are
//! engine's (`td_engine::service_bundle`), shared with the installer; the
//! walk, the companion pairing and the state schema are here.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use td_engine::allocation::{self, Alloc};
use td_engine::service_bundle as bundle;

/// Which tree is checked: a bundle recipe's output, which holds no
/// provenance, or the tree `td-builder bundle` exports, which must.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Stage {
    Recipe,
    Export,
}

/// What the tree must be: the service its manifest names, and the share
/// file, if any, whose td-db schema version is the manifest's
/// `state-version`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Expect<'a> {
    pub(crate) service: &'a str,
    pub(crate) state_schema: Option<&'a str>,
}

/// The deepest directory below `share/`.
const MAX_SHARE_DEPTH: usize = 16;

type Result<T> = std::result::Result<T, String>;

pub(crate) fn text(admission: &Alloc, args: fmt::Arguments<'_>) -> String {
    allocation::format_in(admission, args).unwrap_or_default()
}

/// A load-bearing string: a refused reservation is an error, not "".
pub(crate) fn owned(admission: &Alloc, args: fmt::Arguments<'_>) -> Result<String> {
    allocation::format_in(admission, args)
        .map_err(|_| text(admission, format_args!("allocation refused")))
}

pub(crate) fn at(admission: &Alloc, base: &Path, name: &str) -> Result<PathBuf> {
    // An empty base would make `/NAME`.
    if base.as_os_str().is_empty() {
        return Err(text(
            admission,
            format_args!("an empty path cannot hold {name}"),
        ));
    }
    let refused = |_| text(admission, format_args!("path allocation refused"));
    let mut bytes =
        allocation::copy_vec(admission, base.as_os_str().as_bytes()).map_err(refused)?;
    allocation::push_in(admission, &mut bytes, b'/').map_err(refused)?;
    allocation::extend_from_slice_in(admission, &mut bytes, name.as_bytes()).map_err(refused)?;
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

/// A regular file no one may execute, read whole when at most `limit`.
fn data(admission: &Alloc, path: &Path, name: &str, limit: u64) -> Result<Vec<u8>> {
    match kind(admission, path, name)? {
        Kind::File {
            executable: false,
            len,
        } if len <= limit => {
            fs::read(path).map_err(|e| text(admission, format_args!("read {name}: {e}")))
        }
        Kind::File {
            executable: false, ..
        } => Err(text(
            admission,
            format_args!("{name} exceeds {limit} bytes"),
        )),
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

fn directory(admission: &Alloc, path: &Path, name: &str) -> Result<fs::ReadDir> {
    if kind(admission, path, name)? != Kind::Directory {
        return Err(text(admission, format_args!("{name} is not a directory")));
    }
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
                format_args!("{name}/{} is not a UTF-8 name", raw.to_string_lossy()),
            )
        })?;
        Ok((file, entry.path()))
    })
}

/// Hold the tree at `root` to the bundle layout and rules.
pub(crate) fn check(
    admission: &Alloc,
    root: &Path,
    expect: Expect<'_>,
    stage: Stage,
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
    programs(admission, root)?;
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
        directory(admission, &share, bundle::SHARE)?;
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
    let provenance = at(admission, root, bundle::PROVENANCE)?;
    if stage == Stage::Export {
        let bytes = data(
            admission,
            &provenance,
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
fn programs(admission: &Alloc, root: &Path) -> Result<()> {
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
        match kind(
            admission,
            &path,
            &text(admission, format_args!("bin/{name}")),
        )? {
            Kind::File {
                executable: true, ..
            } => {}
            _ => {
                return Err(text(
                    admission,
                    format_args!("bin/{name} is not an executable regular file"),
                ))
            }
        }
        let bytes =
            fs::read(&path).map_err(|e| text(admission, format_args!("read bin/{name}: {e}")))?;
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
        crate::elf::assert_debug_pair(&path, &companion)?;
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
                std::io::Read::read_exact(
                    &mut fs::File::open(path)
                        .map_err(|e| text(admission, format_args!("open {name}: {e}")))?,
                    &mut magic,
                )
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
pub(crate) mod tests {
    use super::*;
    use crate::elf::tests::synth_profiled_elf;

    pub(crate) const ID: [u8; 20] = [7; 20];
    pub(crate) const MANIFEST: &str = "[service]\nname=demo\ninterface=1\nstate-version=3\n\n\
        [account demo]\n\n[unit demo-server]\ntype=daemon\naccount=demo\n\
        exec=bin/demo-server --serve\n";
    pub(crate) const SCHEMA: &str = "-- the demo store\nstore demo version 3;\n";
    pub(crate) const EXPECT: Expect<'static> = Expect {
        service: "demo",
        state_schema: Some("share/demo.tdb"),
    };
    const ET_EXEC: u16 = 2;
    const ET_DYN: u16 = 3;
    const PIE: &[(u64, u64)] = &[(0x6fff_fffb, 0x0800_0001)];

    /// The profiled fixture as the loader sees an ELF of type `kind`
    /// whose one `PT_DYNAMIC` holds `dynamic`.
    pub(crate) fn elf(id: [u8; 20], kind: u16, dynamic: &[(u64, u64)]) -> Vec<u8> {
        let mut bytes = synth_profiled_elf(&[id], false, false);
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        let phoff = bytes.len();
        let entries = dynamic.len() + 1;
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&((phoff + 56) as u64).to_le_bytes());
        bytes.extend_from_slice(&[0; 16]);
        bytes.extend_from_slice(&((16 * entries) as u64).to_le_bytes());
        bytes.extend_from_slice(&[0; 16]);
        for (tag, value) in dynamic.iter().chain([&(0, 0)]) {
            bytes.extend_from_slice(&tag.to_le_bytes());
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes[0x10..0x12].copy_from_slice(&kind.to_le_bytes());
        bytes[0x20..0x28].copy_from_slice(&(phoff as u64).to_le_bytes());
        bytes[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        bytes[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes());
        bytes[0x12..0x14].copy_from_slice(&62u16.to_le_bytes());
        bytes[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
        bytes
    }

    fn write(path: &Path, bytes: &[u8], mode: u32) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let _ = fs::remove_file(path);
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A one-program bundle recipe output, as a bundle recipe assembles it.
    pub(crate) fn fixture(root: &Path) {
        write(&root.join("manifest"), MANIFEST.as_bytes(), 0o444);
        write(&root.join("bin/demo-server"), &elf(ID, ET_DYN, PIE), 0o555);
        write(
            &root.join("lib/debug/bin/demo-server.debug"),
            &synth_profiled_elf(&[ID], false, true),
            0o444,
        );
        write(
            &root.join("lib/debug/.td-assembly-exception"),
            b"format=1\noutput=demo-bundle\n",
            0o444,
        );
        write(&root.join("share/demo.tdb"), SCHEMA.as_bytes(), 0o444);
        write(&root.join("share/doc/README"), b"demo\n", 0o444);
    }

    fn refused(edit: impl FnOnce(&Path), expect: Expect<'_>, stage: Stage, needle: &str) {
        let dir = crate::test_temp::TempDir::new("bundle-tree").unwrap();
        fixture(dir.path());
        edit(dir.path());
        let error = check(&Alloc::UNLIMITED, dir.path(), expect, stage).unwrap_err();
        assert!(error.contains(needle), "{needle:?} not in {error:?}");
    }

    #[test]
    fn a_bundle_recipe_output_passes() {
        let dir = crate::test_temp::TempDir::new("bundle-tree").unwrap();
        fixture(dir.path());
        check(&Alloc::UNLIMITED, dir.path(), EXPECT, Stage::Recipe).unwrap();
        let unstated = Expect {
            state_schema: None,
            ..EXPECT
        };
        check(&Alloc::UNLIMITED, dir.path(), unstated, Stage::Recipe).unwrap();
        fs::remove_dir_all(dir.path().join("share")).unwrap();
        check(&Alloc::UNLIMITED, dir.path(), unstated, Stage::Recipe).unwrap();
    }

    #[test]
    fn every_program_must_be_a_static_pie() {
        let program =
            |bytes: Vec<u8>| move |root: &Path| write(&root.join("bin/demo-server"), &bytes, 0o555);
        let cases: &[(Vec<u8>, &str)] = &[
            (
                elf(ID, ET_DYN, &[(1, 1), PIE[0]]),
                "bin/demo-server needs shared libraries (DT_NEEDED)",
            ),
            (elf(ID, ET_DYN, &[(29, 1), PIE[0]]), "carries a run path"),
            (elf(ID, ET_EXEC, &[]), "not position-independent (ET_EXEC)"),
            (elf(ID, ET_DYN, &[(0x6fff_fffb, 1)]), "is a shared object"),
            (
                b"#!/bin/sh\nexit 0\n".to_vec(),
                "not a well-formed x86-64 ELF",
            ),
        ];
        for (bytes, needle) in cases {
            refused(program(bytes.clone()), EXPECT, Stage::Recipe, needle);
        }
        let mut interpreted = elf(ID, ET_DYN, PIE);
        // Turn the PT_DYNAMIC header into PT_INTERP.
        let phoff = u64::from_le_bytes(interpreted[0x20..0x28].try_into().unwrap()) as usize;
        interpreted[phoff..phoff + 4].copy_from_slice(&3u32.to_le_bytes());
        refused(
            program(interpreted),
            EXPECT,
            Stage::Recipe,
            "names a program interpreter (PT_INTERP)",
        );
        refused(
            |root| {
                fs::set_permissions(
                    root.join("bin/demo-server"),
                    fs::Permissions::from_mode(0o444),
                )
                .unwrap()
            },
            EXPECT,
            Stage::Recipe,
            "bin/demo-server is not an executable regular file",
        );
        refused(
            |root| write(&root.join("bin/Demo"), &elf(ID, ET_DYN, PIE), 0o555),
            EXPECT,
            Stage::Recipe,
            "bin/Demo is not a program name",
        );
        refused(
            |root| fs::create_dir(root.join("bin/tools")).unwrap(),
            EXPECT,
            Stage::Recipe,
            "bin/tools is not an executable regular file",
        );
    }

    #[test]
    fn every_program_has_its_companion_and_every_companion_its_program() {
        refused(
            |root| fs::remove_file(root.join("lib/debug/bin/demo-server.debug")).unwrap(),
            EXPECT,
            Stage::Recipe,
            "bin/demo-server has no debug companion lib/debug/bin/demo-server.debug",
        );
        refused(
            |root| {
                write(
                    &root.join("lib/debug/bin/demo-server.debug"),
                    &synth_profiled_elf(&[[8; 20]], false, true),
                    0o444,
                )
            },
            EXPECT,
            Stage::Recipe,
            "different GNU build IDs",
        );
        refused(
            |root| {
                write(
                    &root.join("lib/debug/bin/gone.debug"),
                    &synth_profiled_elf(&[ID], false, true),
                    0o444,
                )
            },
            EXPECT,
            Stage::Recipe,
            "a companion of bin/gone, which is not in the bundle",
        );
        refused(
            |root| write(&root.join("lib/debug/bin/notes"), b"x", 0o444),
            EXPECT,
            Stage::Recipe,
            "lib/debug/bin/notes is not a companion name",
        );
        refused(
            |root| fs::create_dir(root.join("lib/debug/bin/other.debug")).unwrap(),
            EXPECT,
            Stage::Recipe,
            "lib/debug/bin/other.debug is not a non-executable regular file",
        );
        refused(
            |root| fs::create_dir(root.join("lib/other")).unwrap(),
            EXPECT,
            Stage::Recipe,
            "lib/ holds only debug/",
        );
        refused(
            |root| fs::create_dir(root.join("lib/debug/share")).unwrap(),
            EXPECT,
            Stage::Recipe,
            "lib/debug/ holds only bin/",
        );
    }

    #[test]
    fn share_holds_only_data_and_nothing_is_linked() {
        refused(
            |root| std::os::unix::fs::symlink("/etc/passwd", root.join("share/passwd")).unwrap(),
            EXPECT,
            Stage::Recipe,
            "share/passwd is a symlink or special file",
        );
        refused(
            |root| std::os::unix::fs::symlink("demo-server", root.join("bin/alias")).unwrap(),
            EXPECT,
            Stage::Recipe,
            "bin/alias is a symlink or special file",
        );
        refused(
            |root| write(&root.join("share/doc/run"), b"#!/bin/sh\n", 0o555),
            EXPECT,
            Stage::Recipe,
            "share/doc/run is executable",
        );
        refused(
            |root| write(&root.join("share/doc/lib.so"), &elf(ID, ET_DYN, &[]), 0o444),
            EXPECT,
            Stage::Recipe,
            "share/doc/lib.so is an ELF",
        );
        refused(
            |root| {
                fs::set_permissions(root.join("manifest"), fs::Permissions::from_mode(0o555))
                    .unwrap()
            },
            EXPECT,
            Stage::Recipe,
            "manifest is executable",
        );
        refused(
            |root| {
                fs::remove_dir_all(root.join("share")).unwrap();
                write(&root.join("share"), b"data\n", 0o444);
            },
            Expect {
                state_schema: None,
                ..EXPECT
            },
            Stage::Recipe,
            "share is not a directory",
        );
        refused(
            |root| {
                let companion = root.join("lib/debug/bin/demo-server.debug");
                let elsewhere = root.join("share/demo-server.debug");
                fs::rename(&companion, &elsewhere).unwrap();
                std::os::unix::fs::symlink(&elsewhere, &companion).unwrap();
            },
            EXPECT,
            Stage::Recipe,
            "lib/debug/bin/demo-server.debug is a symlink or special file",
        );
        let deep = |levels: usize| {
            move |root: &Path| {
                let mut dir = root.join("share");
                for _ in 0..levels {
                    dir.push("d");
                }
                write(&dir.join("file"), b"x", 0o444);
            }
        };
        let dir = crate::test_temp::TempDir::new("bundle-tree").unwrap();
        fixture(dir.path());
        deep(MAX_SHARE_DEPTH)(dir.path());
        check(&Alloc::UNLIMITED, dir.path(), EXPECT, Stage::Recipe).unwrap();
        refused(
            deep(MAX_SHARE_DEPTH + 1),
            EXPECT,
            Stage::Recipe,
            "is deeper than 16 directories below share/",
        );
    }

    #[test]
    fn the_layout_is_closed() {
        refused(
            |root| fs::create_dir(root.join("etc")).unwrap(),
            EXPECT,
            Stage::Recipe,
            "etc does not belong in a bundle recipe output",
        );
        refused(
            |root| write(&root.join("provenance"), b"format=1\n", 0o444),
            EXPECT,
            Stage::Recipe,
            "provenance does not belong in a bundle recipe output",
        );
        refused(|_| {}, EXPECT, Stage::Export, "provenance: No such file");
        refused(
            |root| fs::remove_file(root.join("manifest")).unwrap(),
            EXPECT,
            Stage::Recipe,
            "the bundle has no manifest",
        );
    }

    #[test]
    fn the_manifest_is_validated_against_the_tree() {
        refused(
            |root| {
                write(
                    &root.join("manifest"),
                    MANIFEST.replace("type=daemon", "type=timer").as_bytes(),
                    0o444,
                )
            },
            EXPECT,
            Stage::Recipe,
            "manifest: line 9: ",
        );
        refused(
            |root| {
                write(
                    &root.join("manifest"),
                    MANIFEST
                        .replace("bin/demo-server", "bin/demo-client")
                        .as_bytes(),
                    0o444,
                )
            },
            EXPECT,
            Stage::Recipe,
            "manifest: bin/demo-client is not in the bundle",
        );
        refused(
            |_| {},
            Expect {
                service: "forge",
                ..EXPECT
            },
            Stage::Recipe,
            "the bundle is service forge but its manifest names demo",
        );
        refused(
            |root| {
                write(
                    &root.join("share/demo.tdb"),
                    b"store demo version 4;\n",
                    0o444,
                )
            },
            EXPECT,
            Stage::Recipe,
            "state-version=3 but share/demo.tdb is schema version 4",
        );
        refused(
            |root| write(&root.join("share/demo.tdb"), b"table t {}\n", 0o444),
            EXPECT,
            Stage::Recipe,
            "share/demo.tdb does not begin `store NAME version N;`",
        );
        for outside in ["manifest", "share/../manifest", "share/", "share"] {
            refused(
                |_| {},
                Expect {
                    state_schema: Some(outside),
                    ..EXPECT
                },
                Stage::Recipe,
                "is not a file below share/",
            );
        }
    }
}
