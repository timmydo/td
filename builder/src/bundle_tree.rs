//! td-builder's use of the service bundle tree check
//! (`td_engine::bundle_tree`): each program's debug companion is held to it
//! as a whole ELF pair.

use std::path::Path;
use td_engine::allocation::Alloc;
pub(crate) use td_engine::bundle_tree::{at, owned, text, Expect, Stage};

/// Hold the tree at `root` to the bundle layout and rules.
pub(crate) fn check(
    admission: &Alloc,
    root: &Path,
    expect: Expect<'_>,
    stage: Stage,
) -> Result<(), String> {
    td_engine::bundle_tree::check(
        admission,
        root,
        expect,
        stage,
        crate::elf::assert_debug_pair,
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::elf::tests::synth_profiled_elf;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use td_engine::bundle_tree::MAX_SHARE_DEPTH;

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
